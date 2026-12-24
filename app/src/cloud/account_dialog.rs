//! 云账号添加与编辑弹窗：支持全部 10 家云厂商动态鉴权表单、安全密钥隔离保留、环境标签、只读保护、动态区域拉取与连通性测试。

use std::cell::Cell;

use crate::scale::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::select::Select;
use gpui_kit::component::{h_flex, v_flex, Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use ops_cloud::{AccountIdentity, AccountInput, AuthFieldMode, CloudAccount, ProviderKind, Region};
use ops_i18n::t;

use crate::widgets::choice::{confirmed_value, new_select, Choice, ChoiceSelect};
use crate::widgets::form::{field, mix, switch_row};
use crate::widgets::toast;

use super::store::CloudStore;
use super::ui::{banner, dialog_section, icon_badge, palette, provider_badge, Tone};
use super::{provider_label, CLOUD_ACCOUNTS_CHANGED_TOPIC, CLOUD_LINKS_CHANGED_TOPIC};

/// `AccountDialog` 鉴权扩展字段名（写入 `AccountInput.extra`，绝不含密钥）。
const EXTRA_AUTH_KEYS: &[&str] = &["project_id", "tenant_id", "subscription_id", "client_id"];

/// 禁止写入 `extra` 的敏感键名（防御性兜底清理）。
const FORBIDDEN_EXTRA_KEYS: &[&str] = &[
    "private_key",
    "client_secret",
    "access_key_secret",
    "secret_key",
    "secret_access_key",
    "secret",
    "bearer_token",
    "access_token",
    "refresh_token",
    "service_account_json",
    "password",
    "token",
    "api_key",
    "apikey",
];

/// 解析逗号/换行/空白分隔的区域字符串列表（自动去重并保持顺序）。
fn parse_regions_text(raw: &str) -> Result<Vec<String>, String> {
    let mut regions = Vec::new();
    for part in raw.split([',', '，', ';', '；', '\n', '\r', ' ', '\t']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        ops_cloud::validate_cloud_region(trimmed)?;
        if !regions.iter().any(|r| r == trimmed) {
            regions.push(trimmed.to_string());
        }
    }
    Ok(regions)
}

fn provider_choices() -> Vec<Choice> {
    ProviderKind::ALL
        .iter()
        .map(|p| Choice::new(p.as_str(), provider_label(*p)))
        .collect()
}

fn env_preset_choices() -> Vec<Choice> {
    vec![
        Choice::new("prod", t!("cloud.env.prod")),
        Choice::new("test", t!("cloud.env.test")),
        Choice::new("dev", t!("cloud.env.dev")),
        Choice::new("custom", t!("cloud.env.custom")),
    ]
}

fn detect_env_preset(env: &str) -> (&'static str, bool) {
    let trimmed = env.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "" => ("test", false),
        "prod" => ("prod", false),
        "test" => ("test", false),
        "dev" => ("dev", false),
        _ => ("custom", true),
    }
}

/// 从已有账号的 `extra` JSON 对象读取非敏感字符串字段。
fn read_extra_str(acc: Option<&CloudAccount>, key: &str) -> String {
    acc.and_then(|a| a.extra.get(key))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string()
}

/// 校验 `project_id` 不含非法路径或空白字符。
fn validate_project_id(raw: &str) -> Result<(), String> {
    if raw.contains(['/', '\\', '?', '#', ' ', '\n', '\r', '\t']) {
        return Err(t!("cloud.account.projectIdInvalid"));
    }
    Ok(())
}

/// 校验非空 GCP Service Account JSON 文本的基本结构与必填字段。
fn validate_gcp_sa_json(raw_json: &str, form_project_id: &str) -> Result<(), String> {
    let parsed: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|e| t!("cloud.account.saJsonInvalid", error = e.to_string()))?;
    if !parsed.is_object() {
        return Err(t!(
            "cloud.account.saJsonInvalid",
            error = t!("cloud.account.saJsonMustBeObject")
        ));
    }
    let client_email = parsed["client_email"].as_str().unwrap_or("").trim();
    if client_email.is_empty() {
        return Err(t!(
            "cloud.account.saJsonMissingField",
            field = "client_email"
        ));
    }
    let private_key = parsed["private_key"].as_str().unwrap_or("").trim();
    if private_key.is_empty() {
        return Err(t!(
            "cloud.account.saJsonMissingField",
            field = "private_key"
        ));
    }
    let json_project = parsed["project_id"].as_str().unwrap_or("").trim();
    if form_project_id.trim().is_empty() && json_project.is_empty() {
        return Err(t!("cloud.account.gcpProjectRequired"));
    }
    Ok(())
}

/// 读取可选或必填的单行密钥输入值（编辑同厂商留空返回 `None` 以保留原凭据）。
fn read_optional_secret(
    raw: String,
    is_edit_same: bool,
    require_secret_for_new: bool,
    required_err: impl FnOnce() -> String,
) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if !is_edit_same && require_secret_for_new {
            return Err(required_err());
        }
        Ok(None)
    } else {
        Ok(Some(trimmed.to_string()))
    }
}

/// 准备提交给鉴权验证或区域发现的表单输入上下文。
#[derive(Debug)]
enum CredentialRequest {
    /// 直接复用数据库中已保存账号的完整配置与凭据。
    StoredAccount(String),
    /// 编辑模式下密钥留空但非敏感 `extra`/AK 已修改，需在后台拼装原 Keychain 密钥进行验证。
    EditWithUpdatedExtra {
        account_id: String,
        input: AccountInput,
    },
    /// 直接使用界面填写的新凭据进行验证。
    FreshInput(AccountInput),
}

/// 添加或编辑云账号对话框。
pub struct AccountDialog {
    store: Entity<CloudStore>,
    editing: Option<CloudAccount>,
    provider: ProviderKind,
    provider_select: Entity<ChoiceSelect>,
    env_preset_select: Entity<ChoiceSelect>,
    env_preset: String,
    env_custom_mode: bool,
    pub name_input: Entity<InputState>,
    pub ak_input: Entity<InputState>,
    pub sk_input: Entity<InputState>,
    pub project_id_input: Entity<InputState>,
    pub sa_json_input: Entity<TextareaState>,
    pub tenant_id_input: Entity<InputState>,
    pub subscription_id_input: Entity<InputState>,
    pub client_id_input: Entity<InputState>,
    pub client_secret_input: Entity<InputState>,
    pub api_token_input: Entity<InputState>,
    pub env_input: Entity<InputState>,
    pub auto_sync_input: Entity<InputState>,
    pub regions_input: Entity<InputState>,
    available_regions: Vec<Region>,
    pub read_only: bool,
    pub enabled: bool,
    saving: bool,
    testing: bool,
    test_seq: u64,
    discovering: bool,
    discover_seq: u64,
    test_result: Option<Result<AccountIdentity, String>>,
    form_error: Option<String>,
    _subs: Vec<Subscription>,
}

impl AccountDialog {
    /// 打开添加或编辑云账号弹窗。
    pub fn open(
        store: Entity<CloudStore>,
        editing: Option<CloudAccount>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let title: SharedString = if editing.is_some() {
            t!("cloud.account.editTitle")
        } else {
            t!("cloud.account.addTitle")
        }
        .into();
        let view = cx.new(|cx| Self::new(store, editing, window, cx));
        let shown = view.clone();
        let footer_view = view.clone();
        let first_focus = view.read(cx).name_input.clone();
        let need_focus = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if need_focus.replace(false) {
                first_focus.focus_handle(cx).focus(window, cx);
            }
            let footer = footer_view.read(cx).render_footer(footer_view.clone(), cx);
            let is_saving = footer_view.read(cx).saving;
            dialog
                .title(title.clone())
                .w(px(640.))
                .overlay_closable(false)
                .keyboard(!is_saving)
                .close_button(!is_saving)
                .child(shown.clone())
                .footer(footer)
        });
        view
    }

    /// 返回当前弹窗选中的云厂商。
    pub fn selected_provider(&self) -> ProviderKind {
        self.provider
    }

    fn new(
        store: Entity<CloudStore>,
        editing: Option<CloudAccount>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let provider = editing
            .as_ref()
            .map(|a| a.provider)
            .unwrap_or(ProviderKind::Aliyun);
        let default_regions = provider.default_regions();
        let initial_regions = editing
            .as_ref()
            .map(|a| a.regions.join(", "))
            .unwrap_or_else(|| {
                default_regions
                    .first()
                    .map(|r| r.id.clone())
                    .unwrap_or_default()
            });
        let initial_env = editing
            .as_ref()
            .map(|a| a.env.clone())
            .unwrap_or_else(|| "test".to_string());
        let (preset, custom_mode) = detect_env_preset(&initial_env);

        let provider_select =
            cx.new(|cx| new_select(provider_choices(), provider.as_str(), window, cx));
        let env_preset_select = cx.new(|cx| new_select(env_preset_choices(), preset, window, cx));

        let name_val = editing.as_ref().map(|a| a.name.clone()).unwrap_or_default();
        let ak_val = editing
            .as_ref()
            .map(|a| a.access_key_id.clone())
            .unwrap_or_default();
        let project_id_val = read_extra_str(editing.as_ref(), "project_id");
        let tenant_id_val = read_extra_str(editing.as_ref(), "tenant_id");
        let subscription_id_val = read_extra_str(editing.as_ref(), "subscription_id");
        let client_id_val = read_extra_str(editing.as_ref(), "client_id");

        let is_edit = editing.is_some();

        let name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.namePlaceholder"))
                .default_value(name_val)
        });
        let ak_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.akPlaceholder"))
                .default_value(ak_val)
        });
        let sk_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(Self::secret_placeholder(is_edit, AuthFieldMode::AkSk))
                .masked(true)
        });
        let project_id_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(Self::project_id_placeholder(provider))
                .default_value(project_id_val)
        });
        // 敏感 Service Account JSON 永不回填明文，编辑时保持空白占位符提示
        let sa_json_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(Self::secret_placeholder(
                    is_edit,
                    AuthFieldMode::GcpServiceAccount,
                ))
                .auto_grow(3, 5)
        });
        let tenant_id_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.tenantIdPlaceholder"))
                .default_value(tenant_id_val)
        });
        let subscription_id_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.subscriptionIdPlaceholder"))
                .default_value(subscription_id_val)
        });
        let client_id_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.clientIdPlaceholder"))
                .default_value(client_id_val)
        });
        let client_secret_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(Self::secret_placeholder(
                    is_edit,
                    AuthFieldMode::AzureServicePrincipal,
                ))
                .masked(true)
        });
        let api_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(Self::secret_placeholder(
                    is_edit,
                    AuthFieldMode::BearerToken,
                ))
                .masked(true)
        });

        let initial_auto_sync = editing
            .as_ref()
            .map(|a| a.auto_sync_minutes.max(0).to_string())
            .unwrap_or_else(|| "0".to_string());
        let env_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.envCustomPlaceholder"))
                .default_value(initial_env)
        });
        let auto_sync_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("0")
                .default_value(initial_auto_sync)
        });
        let regions_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("cloud.account.regionsPlaceholder"))
                .default_value(initial_regions)
        });

        let subs = vec![
            cx.subscribe_in(&provider_select, window, |this, _, ev, window, cx| {
                if let Some(val) = confirmed_value(ev) {
                    if let Ok(kind) = ProviderKind::parse(&val) {
                        this.change_provider(kind, window, cx);
                    }
                }
            }),
            cx.subscribe_in(&env_preset_select, window, |this, _, ev, window, cx| {
                if let Some(val) = confirmed_value(ev) {
                    this.env_preset = val.clone();
                    this.env_custom_mode = val == "custom";
                    if !this.env_custom_mode {
                        let env_val = val.clone();
                        this.env_input
                            .update(cx, |s, cx| s.set_value(env_val, window, cx));
                    }
                    cx.notify();
                }
            }),
        ];

        Self {
            store,
            read_only: editing.as_ref().is_some_and(|a| a.read_only),
            enabled: editing.as_ref().is_none_or(|a| a.enabled),
            editing,
            provider,
            provider_select,
            env_preset_select,
            env_preset: preset.to_string(),
            env_custom_mode: custom_mode,
            name_input,
            ak_input,
            sk_input,
            project_id_input,
            sa_json_input,
            tenant_id_input,
            subscription_id_input,
            client_id_input,
            client_secret_input,
            api_token_input,
            env_input,
            auto_sync_input,
            regions_input,
            available_regions: default_regions,
            saving: false,
            testing: false,
            test_seq: 0,
            discovering: false,
            discover_seq: 0,
            test_result: None,
            form_error: None,
            _subs: subs,
        }
    }

    fn secret_placeholder(is_edit_same_provider: bool, mode: AuthFieldMode) -> String {
        match mode {
            AuthFieldMode::GcpServiceAccount => {
                if is_edit_same_provider {
                    t!("cloud.account.saJsonKeepPlaceholder")
                } else {
                    t!("cloud.account.saJsonPlaceholder")
                }
            }
            AuthFieldMode::AzureServicePrincipal => {
                if is_edit_same_provider {
                    t!("cloud.account.secretKeepPlaceholder")
                } else {
                    t!("cloud.account.clientSecretPlaceholder")
                }
            }
            AuthFieldMode::BearerToken => {
                if is_edit_same_provider {
                    t!("cloud.account.secretKeepPlaceholder")
                } else {
                    t!("cloud.account.apiTokenPlaceholder")
                }
            }
            AuthFieldMode::AkSk | AuthFieldMode::AkSkWithProject => {
                if is_edit_same_provider {
                    t!("cloud.account.secretKeepPlaceholder")
                } else {
                    t!("cloud.account.skPlaceholder")
                }
            }
        }
    }

    fn project_id_placeholder(provider: ProviderKind) -> String {
        if provider == ProviderKind::Gcp {
            t!("cloud.account.gcpProjectIdPlaceholder")
        } else {
            t!("cloud.account.projectIdPlaceholder")
        }
    }

    fn is_editing_same_provider(&self) -> bool {
        self.editing
            .as_ref()
            .is_some_and(|a| a.provider == self.provider)
    }

    fn missing_secret_error(&self) -> String {
        match self.provider.auth_field_mode() {
            AuthFieldMode::AkSk | AuthFieldMode::AkSkWithProject => t!("cloud.account.skRequired"),
            AuthFieldMode::GcpServiceAccount => t!("cloud.account.saJsonRequired"),
            AuthFieldMode::AzureServicePrincipal => t!("cloud.account.clientSecretRequired"),
            AuthFieldMode::BearerToken => t!("cloud.account.apiTokenRequired"),
        }
    }

    fn change_provider(
        &mut self,
        provider: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing.is_some() || self.provider == provider {
            return;
        }
        self.provider = provider;
        self.available_regions = provider.default_regions();
        self.test_result = None;
        self.form_error = None;
        // 作废切换到其他厂商前发起的在途测试与区域拉取请求
        self.test_seq += 1;
        self.discover_seq += 1;
        self.testing = false;
        self.discovering = false;
        if self.editing.is_none() {
            let first = self
                .available_regions
                .first()
                .map(|r| r.id.clone())
                .unwrap_or_default();
            self.regions_input
                .update(cx, |s, cx| s.set_value(first, window, cx));
        }
        let is_edit_same = self.is_editing_same_provider();
        self.sk_input.update(cx, |s, cx| {
            s.set_placeholder(
                Self::secret_placeholder(is_edit_same, AuthFieldMode::AkSk),
                window,
                cx,
            )
        });
        self.sa_json_input.update(cx, |s, cx| {
            s.set_placeholder(
                Self::secret_placeholder(is_edit_same, AuthFieldMode::GcpServiceAccount),
                window,
                cx,
            )
        });
        self.client_secret_input.update(cx, |s, cx| {
            s.set_placeholder(
                Self::secret_placeholder(is_edit_same, AuthFieldMode::AzureServicePrincipal),
                window,
                cx,
            )
        });
        self.api_token_input.update(cx, |s, cx| {
            s.set_placeholder(
                Self::secret_placeholder(is_edit_same, AuthFieldMode::BearerToken),
                window,
                cx,
            )
        });
        self.project_id_input.update(cx, |s, cx| {
            s.set_placeholder(Self::project_id_placeholder(provider), window, cx)
        });
        cx.notify();
    }

    /// 切换区域芯片的选中状态并写回区域文本输入框。
    fn toggle_region_chip(&mut self, region_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let current_raw = self.regions_input.read(cx).value().to_string();
        let mut list: Vec<String> = current_raw
            .split([',', '，', ';', '；', '\n', '\r', ' ', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if let Some(pos) = list.iter().position(|r| r == region_id) {
            list.remove(pos);
        } else {
            list.push(region_id.to_string());
        }
        let next = list.join(", ");
        self.regions_input
            .update(cx, |s, cx| s.set_value(next, window, cx));
        cx.notify();
    }

    fn current_region_list(&self, cx: &App) -> Vec<String> {
        self.regions_input
            .read(cx)
            .value()
            .split([',', '，', ';', '；', '\n', '\r', ' ', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    }

    /// 构造并清洗非敏感 `extra` JSON 对象（绝不写入任何密钥或 SA JSON）。
    fn build_base_extra_map(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut map = if self.is_editing_same_provider() {
            self.editing
                .as_ref()
                .and_then(|a| a.extra.as_object())
                .cloned()
                .unwrap_or_default()
        } else {
            serde_json::Map::new()
        };
        for key in EXTRA_AUTH_KEYS {
            map.remove(*key);
        }
        for key in FORBIDDEN_EXTRA_KEYS {
            map.remove(*key);
        }
        map
    }

    /// 按当前厂商的 `AuthFieldMode` 收集并校验鉴权字段（返回 `(access_key_id, access_key_secret, extra)`）。
    fn collect_auth_fields(
        &self,
        require_secret_for_new: bool,
        cx: &App,
    ) -> Result<(String, Option<String>, serde_json::Value), String> {
        let is_edit_same = self.is_editing_same_provider();
        let mut extra_map = self.build_base_extra_map();

        match self.provider.auth_field_mode() {
            AuthFieldMode::AkSk | AuthFieldMode::AkSkWithProject => {
                let ak = self.ak_input.read(cx).value().trim().to_string();
                if ak.is_empty() {
                    return Err(t!("cloud.account.akRequired"));
                }
                let secret = read_optional_secret(
                    self.sk_input.read(cx).value().to_string(),
                    is_edit_same,
                    require_secret_for_new,
                    || t!("cloud.account.skRequired"),
                )?;
                if self.provider.auth_field_mode() == AuthFieldMode::AkSkWithProject {
                    let project_id = self.project_id_input.read(cx).value().trim().to_string();
                    if !project_id.is_empty() {
                        validate_project_id(&project_id)?;
                        extra_map.insert(
                            "project_id".to_string(),
                            serde_json::Value::String(project_id),
                        );
                    }
                }
                Ok((ak, secret, serde_json::Value::Object(extra_map)))
            }
            AuthFieldMode::GcpServiceAccount => {
                let project_id = self.project_id_input.read(cx).value().trim().to_string();
                if !project_id.is_empty() {
                    validate_project_id(&project_id)?;
                    extra_map.insert(
                        "project_id".to_string(),
                        serde_json::Value::String(project_id.clone()),
                    );
                }
                let sa_raw = self.sa_json_input.read(cx).value().trim().to_string();
                let secret = if sa_raw.is_empty() {
                    if !is_edit_same && require_secret_for_new {
                        return Err(t!("cloud.account.saJsonRequired"));
                    }
                    None
                } else {
                    validate_gcp_sa_json(&sa_raw, &project_id)?;
                    // Service Account JSON 必须写入 access_key_secret（Keychain），绝不写入 extra
                    Some(sa_raw)
                };
                Ok((String::new(), secret, serde_json::Value::Object(extra_map)))
            }
            AuthFieldMode::AzureServicePrincipal => {
                let tenant_id = self.tenant_id_input.read(cx).value().trim().to_string();
                if tenant_id.is_empty() {
                    return Err(t!("cloud.account.tenantIdRequired"));
                }
                let subscription_id = self
                    .subscription_id_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                if subscription_id.is_empty() {
                    return Err(t!("cloud.account.subscriptionIdRequired"));
                }
                let client_id = self.client_id_input.read(cx).value().trim().to_string();
                if client_id.is_empty() {
                    return Err(t!("cloud.account.clientIdRequired"));
                }
                extra_map.insert(
                    "tenant_id".to_string(),
                    serde_json::Value::String(tenant_id),
                );
                extra_map.insert(
                    "subscription_id".to_string(),
                    serde_json::Value::String(subscription_id),
                );
                extra_map.insert(
                    "client_id".to_string(),
                    serde_json::Value::String(client_id),
                );

                let secret = read_optional_secret(
                    self.client_secret_input.read(cx).value().to_string(),
                    is_edit_same,
                    require_secret_for_new,
                    || t!("cloud.account.clientSecretRequired"),
                )?;
                Ok((String::new(), secret, serde_json::Value::Object(extra_map)))
            }
            AuthFieldMode::BearerToken => {
                let secret = read_optional_secret(
                    self.api_token_input.read(cx).value().to_string(),
                    is_edit_same,
                    require_secret_for_new,
                    || t!("cloud.account.apiTokenRequired"),
                )?;
                Ok((String::new(), secret, serde_json::Value::Object(extra_map)))
            }
        }
    }

    /// 从表单收集并校验 `AccountInput`。
    fn collect_input(
        &self,
        require_secret_for_new: bool,
        cx: &App,
    ) -> Result<AccountInput, String> {
        let name = self.name_input.read(cx).value().trim().to_string();
        if name.is_empty() && require_secret_for_new {
            return Err(t!("cloud.account.nameRequired"));
        }
        let (ak, access_key_secret, extra) =
            self.collect_auth_fields(require_secret_for_new, cx)?;
        let regions = parse_regions_text(&self.regions_input.read(cx).value())?;
        let env = if self.env_custom_mode {
            self.env_input.read(cx).value().trim().to_string()
        } else {
            self.env_preset.clone()
        };
        let auto_sync_raw = self.auto_sync_input.read(cx).value().trim().to_string();
        let auto_sync_minutes: i64 = if auto_sync_raw.is_empty() {
            0
        } else {
            auto_sync_raw
                .parse::<i64>()
                .ok()
                .filter(|v| (0..=43_200).contains(v))
                .ok_or_else(|| t!("cloud.account.autoSyncInvalid"))?
        };
        Ok(AccountInput {
            provider: self.provider,
            name,
            access_key_id: ak,
            access_key_secret: access_key_secret.map(Into::into),
            extra,
            regions,
            env,
            read_only: self.read_only,
            enabled: self.enabled,
            auto_sync_minutes,
        })
    }

    /// 构建测试连通性与获取区域列表所需的凭据请求（编辑时自动附带最新 `extra`）。
    fn prepare_credential_request(&mut self, cx: &App) -> Result<CredentialRequest, String> {
        let mut inp = self.collect_input(false, cx)?;
        if inp.name.is_empty() {
            inp.name = "test".to_string();
        }
        if inp.access_key_secret.is_some() {
            return Ok(CredentialRequest::FreshInput(inp));
        }

        let Some(acc) = self
            .editing
            .as_ref()
            .filter(|a| a.provider == self.provider)
        else {
            return Err(self.missing_secret_error());
        };

        let ak_unchanged = inp.access_key_id.trim() == acc.access_key_id.trim();
        let extra_unchanged = inp.extra == acc.extra;
        if ak_unchanged && extra_unchanged {
            Ok(CredentialRequest::StoredAccount(acc.id.clone()))
        } else {
            Ok(CredentialRequest::EditWithUpdatedExtra {
                account_id: acc.id.clone(),
                input: inp,
            })
        }
    }

    /// 将 `CredentialRequest` 分发给已保存账号或带最新 `extra` 的表单输入处理函数。
    fn execute_credential_request<T>(
        db: &ops_core::db::Database,
        req: CredentialRequest,
        with_stored: impl FnOnce(&ops_core::db::Database, &str) -> Result<T, ops_cloud::CloudError>,
        with_input: impl FnOnce(&AccountInput) -> Result<T, ops_cloud::CloudError>,
    ) -> Result<T, ops_cloud::CloudError> {
        match req {
            CredentialRequest::StoredAccount(id) => with_stored(db, &id),
            CredentialRequest::EditWithUpdatedExtra {
                account_id,
                mut input,
            } => {
                let cred = ops_cloud::store::get_account_credential(db, &account_id)?;
                input.access_key_secret = Some(cred.access_key_secret.clone().into());
                with_input(&input)
            }
            CredentialRequest::FreshInput(input) => with_input(&input),
        }
    }

    /// 测试凭据连通性。
    pub fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.testing {
            return;
        }
        self.form_error = None;
        self.test_result = None;
        let req = match self.prepare_credential_request(cx) {
            Ok(req) => req,
            Err(err) => {
                self.form_error = Some(err);
                cx.notify();
                return;
            }
        };

        self.test_seq += 1;
        let req_seq = self.test_seq;
        self.testing = true;
        cx.notify();
        let core = crate::services::core(cx);
        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                Self::execute_credential_request(
                    &core.db,
                    req,
                    ops_cloud::service::test_account_connection,
                    ops_cloud::service::verify_account_input,
                )
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                if req_seq != this.test_seq {
                    return;
                }
                this.testing = false;
                match res {
                    Ok(Ok(identity)) => {
                        toast::success(
                            window,
                            cx,
                            t!("cloud.account.testSuccess", accountId = identity.account_id),
                        );
                        this.test_result = Some(Ok(identity));
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        toast::error(window, cx, t!("cloud.account.testFailed", error = msg));
                        this.test_result = Some(Err(msg));
                    }
                    Err(err) => {
                        toast::error(window, cx, t!("cloud.account.testFailed", error = err));
                        this.test_result = Some(Err(err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 动态获取云厂商可用区域列表。
    pub fn discover_regions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.discovering {
            return;
        }
        self.form_error = None;
        let req = match self.prepare_credential_request(cx) {
            Ok(req) => req,
            Err(err) => {
                self.form_error = Some(err);
                cx.notify();
                return;
            }
        };

        self.discover_seq += 1;
        let req_seq = self.discover_seq;
        self.discovering = true;
        cx.notify();
        let core = crate::services::core(cx);
        cx.spawn_in(window, async move |this, cx| {
            let res = ops_core::rt::run_blocking(move || {
                Self::execute_credential_request(
                    &core.db,
                    req,
                    ops_cloud::service::discover_regions,
                    ops_cloud::service::discover_regions_with_input,
                )
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                if req_seq != this.discover_seq {
                    return;
                }
                this.discovering = false;
                match res {
                    Ok(Ok(regions)) => {
                        toast::success(
                            window,
                            cx,
                            t!("cloud.account.regionsLoaded", count = regions.len()),
                        );
                        if !regions.is_empty() {
                            this.available_regions = regions;
                        }
                    }
                    Ok(Err(err)) => {
                        toast::error(
                            window,
                            cx,
                            t!("cloud.account.regionsLoadFailed", error = err),
                        );
                    }
                    Err(err) => {
                        toast::error(
                            window,
                            cx,
                            t!("cloud.account.regionsLoadFailed", error = err),
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 复制当前云厂商推荐的最小权限策略 JSON。
    fn copy_policy(&self, window: &mut Window, cx: &mut Context<Self>) {
        let policy = self.provider.least_privilege_policy().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(policy));
        toast::success(window, cx, t!("cloud.account.policyCopied"));
    }

    /// 保存新建或编辑的云账号。
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.form_error = None;
        let input = match self.collect_input(true, cx) {
            Ok(inp) => inp,
            Err(err) => {
                self.form_error = Some(err);
                cx.notify();
                return;
            }
        };
        if input.name.trim().is_empty() {
            self.form_error = Some(t!("cloud.account.nameRequired"));
            cx.notify();
            return;
        }

        self.saving = true;
        cx.notify();
        let editing_id = self.editing.as_ref().map(|a| a.id.clone());
        let core = crate::services::core(cx);
        let store = self.store.clone();
        cx.spawn_in(window, async move |this, cx| {
            let is_edit = editing_id.is_some();
            let core_call = core.clone();
            let res = ops_core::rt::run_blocking(move || match editing_id {
                Some(id) => ops_cloud::service::update_account(&core_call.db, &id, input),
                None => ops_cloud::service::create_account(&core_call.db, input),
            })
            .await;

            // 成功写库后先无条件通过全局事件通知页面与资产树刷新（解耦弹窗 Entity 存活状态）
            if matches!(res, Ok(Ok(_))) {
                core.events
                    .publish(CLOUD_ACCOUNTS_CHANGED_TOPIC, serde_json::json!({}));
                core.events
                    .publish(CLOUD_LINKS_CHANGED_TOPIC, serde_json::json!({}));
                let _ = cx.update(|window, cx| {
                    toast::success(
                        window,
                        cx,
                        if is_edit {
                            t!("cloud.account.updated")
                        } else {
                            t!("cloud.account.created")
                        },
                    );
                    store.update(cx, |s, cx| s.reload(cx));
                });
            }

            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match res {
                    Ok(Ok(_acc)) => {
                        window.close_dialog(cx);
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        this.form_error = Some(msg.clone());
                        toast::error(window, cx, t!("common.operationFailed", error = msg));
                        cx.notify();
                    }
                    Err(err) => {
                        this.form_error = Some(err.clone());
                        toast::error(window, cx, t!("common.operationFailed", error = err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 渲染弹窗底部固定操作按钮栏（含细顶边分隔，确保表单滚动时按钮始终可见）。
    fn render_footer(&self, view: Entity<Self>, cx: &App) -> AnyElement {
        let p = palette(cx);
        let copy_view = view.clone();
        let test_view = view.clone();
        let save_view = view;
        h_flex()
            .w_full()
            .pt(px(12.))
            .border_t_1()
            .border_color(p.border)
            .justify_between()
            .items_center()
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("cloud-account-copy-policy")
                            .small()
                            .icon(Icon::new(IconName::Copy))
                            .label(t!("cloud.account.copyPolicy"))
                            .on_click(move |_, window, cx| {
                                copy_view.update(cx, |this, cx| this.copy_policy(window, cx));
                            }),
                    )
                    .child(
                        Button::new("cloud-account-test")
                            .small()
                            .icon(Icon::new(IconName::Plug))
                            .label(t!("cloud.account.testConnection"))
                            .loading(self.testing)
                            .on_click(move |_, window, cx| {
                                test_view.update(cx, |this, cx| this.test_connection(window, cx));
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new("cloud-account-cancel")
                            .label(t!("common.cancel"))
                            .disabled(self.saving)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("cloud-account-save")
                            .primary()
                            .label(t!("common.save"))
                            .loading(self.saving)
                            .on_click(move |_, window, cx| {
                                save_view.update(cx, |this, cx| this.submit(window, cx));
                            }),
                    ),
            )
            .into_any_element()
    }

    /// 根据当前厂商的 `AuthFieldMode` 动态渲染鉴权输入区。
    fn render_auth_fields(&self, cx: &App) -> AnyElement {
        let ui = crate::theme::ui(cx);
        let ak_sk_row = || {
            h_flex()
                .gap(px(10.))
                .items_start()
                .child(
                    field(
                        t!("cloud.account.accessKeyId"),
                        div()
                            .id("cloud-account-ak")
                            .test_support()
                            .child(Input::new(&self.ak_input)),
                        None,
                        cx,
                    )
                    .flex_1(),
                )
                .child(
                    field(
                        t!("cloud.account.accessKeySecret"),
                        div()
                            .id("cloud-account-sk")
                            .test_support()
                            .child(Input::new(&self.sk_input).mask_toggle()),
                        None,
                        cx,
                    )
                    .flex_1(),
                )
        };

        match self.provider.auth_field_mode() {
            AuthFieldMode::AkSk => ak_sk_row().into_any_element(),
            AuthFieldMode::AkSkWithProject => v_flex()
                .gap(px(10.))
                .child(ak_sk_row())
                .child(
                    v_flex()
                        .gap(px(4.))
                        .child(field(
                            t!("cloud.account.projectId"),
                            div()
                                .id("cloud-account-project-id")
                                .test_support()
                                .child(Input::new(&self.project_id_input)),
                            None,
                            cx,
                        ))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(ui.text_muted)
                                .child(t!("cloud.account.huaweiProjectHint")),
                        ),
                )
                .into_any_element(),
            AuthFieldMode::GcpServiceAccount => v_flex()
                .gap(px(10.))
                .child(field(
                    t!("cloud.account.projectId"),
                    div()
                        .id("cloud-account-project-id")
                        .test_support()
                        .child(Input::new(&self.project_id_input)),
                    None,
                    cx,
                ))
                .child(field(
                    t!("cloud.account.saJson"),
                    div()
                        .id("cloud-account-sa-json")
                        .test_support()
                        .child(Textarea::new(&self.sa_json_input)),
                    None,
                    cx,
                ))
                .into_any_element(),
            AuthFieldMode::AzureServicePrincipal => v_flex()
                .gap(px(10.))
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_start()
                        .child(
                            field(
                                t!("cloud.account.tenantId"),
                                div()
                                    .id("cloud-account-tenant-id")
                                    .test_support()
                                    .child(Input::new(&self.tenant_id_input)),
                                None,
                                cx,
                            )
                            .flex_1(),
                        )
                        .child(
                            field(
                                t!("cloud.account.subscriptionId"),
                                div()
                                    .id("cloud-account-subscription-id")
                                    .test_support()
                                    .child(Input::new(&self.subscription_id_input)),
                                None,
                                cx,
                            )
                            .flex_1(),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_start()
                        .child(
                            field(
                                t!("cloud.account.clientId"),
                                div()
                                    .id("cloud-account-client-id")
                                    .test_support()
                                    .child(Input::new(&self.client_id_input)),
                                None,
                                cx,
                            )
                            .flex_1(),
                        )
                        .child(
                            field(
                                t!("cloud.account.clientSecret"),
                                div()
                                    .id("cloud-account-client-secret")
                                    .test_support()
                                    .child(Input::new(&self.client_secret_input).mask_toggle()),
                                None,
                                cx,
                            )
                            .flex_1(),
                        ),
                )
                .into_any_element(),
            AuthFieldMode::BearerToken => field(
                t!("cloud.account.apiToken"),
                div()
                    .id("cloud-account-api-token")
                    .test_support()
                    .child(Input::new(&self.api_token_input).mask_toggle()),
                None,
                cx,
            )
            .into_any_element(),
        }
    }
}

impl Render for AccountDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = crate::theme::ui(cx);
        let p = palette(cx);
        let selected_regions = self.current_region_list(cx);
        let chip_active_fg = if ui.is_dark {
            mix(ui.primary, gpui_kit::white(), 0.28)
        } else {
            mix(ui.primary, gpui_kit::black(), 0.20)
        };
        let chip_active_bg = ui.primary.opacity(if ui.is_dark { 0.22 } else { 0.12 });
        let chip_hover_bg = p.hover;
        let chip_idle_bg = p.surface;
        let chip_idle_border = p.border_strong;
        let chips = self
            .available_regions
            .iter()
            .enumerate()
            .map(|(ix, region)| {
                let rid = region.id.clone();
                let active = selected_regions.iter().any(|r| r == &rid);
                let label = if region.name.trim().is_empty() || region.name == region.id {
                    region.id.clone()
                } else {
                    format!("{} ({})", region.id, region.name)
                };
                h_flex()
                    .id(("cloud-region-chip", ix))
                    .test_support()
                    .items_center()
                    .gap(px(4.))
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .border_1()
                    .cursor_pointer()
                    .text_size(px(11.))
                    .when(active, |d| {
                        d.font_weight(FontWeight::MEDIUM)
                            .border_color(ui.primary)
                            .bg(chip_active_bg)
                            .text_color(chip_active_fg)
                            .child(Icon::new(IconName::Check).size(px(11.)).flex_none())
                    })
                    .when(!active, |d| {
                        d.border_color(chip_idle_border)
                            .bg(chip_idle_bg)
                            .text_color(ui.text_secondary)
                            .hover(move |s| {
                                s.border_color(ui.primary.opacity(0.60)).bg(chip_hover_bg)
                            })
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_region_chip(&rid, window, cx);
                    }))
                    .child(label)
            });

        v_flex()
            .id("cloud-account-dialog")
            .test_support()
            .gap(px(12.))
            // 1. 基础信息分节（云厂商 + 品牌徽章 + 账号名称）
            .child(
                dialog_section(t!("cloud.account.sectionBasic"), Some(IconName::Cloud), cx).child(
                    h_flex()
                        .gap(px(10.))
                        .items_start()
                        .child(
                            field(
                                t!("cloud.account.provider"),
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .child(
                                        div()
                                            .id("cloud-account-provider")
                                            .test_support()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                Select::new(&self.provider_select)
                                                    .disabled(self.editing.is_some()),
                                            ),
                                    )
                                    .child(provider_badge(self.provider, cx)),
                                None,
                                cx,
                            )
                            .w(px(280.))
                            .flex_none(),
                        )
                        .child(
                            field(
                                t!("cloud.account.name"),
                                div()
                                    .id("cloud-account-name")
                                    .test_support()
                                    .child(Input::new(&self.name_input)),
                                None,
                                cx,
                            )
                            .flex_1(),
                        ),
                ),
            )
            // 2. 鉴权凭据分节（按 AuthFieldMode 动态渲染）
            .child(
                dialog_section(
                    t!("cloud.account.sectionAuth"),
                    Some(IconName::KeyRound),
                    cx,
                )
                .child(self.render_auth_fields(cx)),
            )
            // 3. 环境标签、定时同步与区域范围分节
            .child(
                dialog_section(t!("cloud.account.sectionSync"), Some(IconName::Globe), cx)
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_start()
                            .child(
                                field(
                                    t!("cloud.account.env"),
                                    div()
                                        .id("cloud-account-env")
                                        .test_support()
                                        .child(Select::new(&self.env_preset_select)),
                                    None,
                                    cx,
                                )
                                .w(px(150.))
                                .flex_none(),
                            )
                            .when(self.env_custom_mode, |d| {
                                d.child(
                                    field(
                                        t!("cloud.account.envCustom"),
                                        Input::new(&self.env_input),
                                        None,
                                        cx,
                                    )
                                    .flex_1(),
                                )
                            })
                            .child(
                                field(
                                    t!("cloud.account.autoSyncMinutes"),
                                    div()
                                        .id("cloud-account-auto-sync")
                                        .test_support()
                                        .child(Input::new(&self.auto_sync_input)),
                                    None,
                                    cx,
                                )
                                .flex_1(),
                            ),
                    )
                    .child(div().w_full().h(px(1.)).bg(p.border))
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(ui.text_secondary)
                                            .child(t!("cloud.account.regions")),
                                    )
                                    .child(
                                        Button::new("cloud-account-discover-regions")
                                            .outline()
                                            .xsmall()
                                            .icon(Icon::new(IconName::RefreshCw))
                                            .label(t!("cloud.account.discoverRegions"))
                                            .loading(self.discovering)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.discover_regions(window, cx);
                                            })),
                                    ),
                            )
                            .child(Input::new(&self.regions_input))
                            .child(
                                div()
                                    .id("cloud-account-regions-scroll")
                                    .max_h(px(84.))
                                    .overflow_y_scroll()
                                    .child(h_flex().flex_wrap().gap(px(6.)).children(chips)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(ui.text_muted)
                                    .child(t!("cloud.account.regionsHint")),
                            ),
                    ),
            )
            // 4. 安全与可用性开关分节
            .child({
                let weak_ro = cx.entity().downgrade();
                let weak_en = cx.entity().downgrade();
                dialog_section(
                    t!("cloud.account.sectionSecurity"),
                    Some(IconName::ShieldCheck),
                    cx,
                )
                .child(switch_row(
                    "cloud-account-readonly",
                    self.read_only,
                    t!("cloud.account.readOnly"),
                    t!("cloud.account.readOnlyHint"),
                    move |checked, _, cx| {
                        let _ = weak_ro.update(cx, |this, cx| {
                            this.read_only = checked;
                            cx.notify();
                        });
                    },
                    cx,
                ))
                .child(div().w_full().h(px(1.)).bg(p.border))
                .child(switch_row(
                    "cloud-account-enabled",
                    self.enabled,
                    t!("cloud.account.enabled"),
                    t!("cloud.account.enabledHint"),
                    move |checked, _, cx| {
                        let _ = weak_en.update(cx, |this, cx| {
                            this.enabled = checked;
                            cx.notify();
                        });
                    },
                    cx,
                ))
            })
            // 连通性测试结果与表单错误横幅
            .when_some(self.test_result.as_ref(), |d, res| match res {
                Ok(identity) => d.child(banner(
                    Tone::Success,
                    IconName::CircleCheck,
                    Some(t!("cloud.account.testConnection").into()),
                    format!("{} ({})", identity.account_id, identity.display_name),
                    cx,
                )),
                Err(msg) => d.child(banner(
                    Tone::Danger,
                    IconName::CircleX,
                    None,
                    msg.clone(),
                    cx,
                )),
            })
            .when_some(self.form_error.as_ref(), |d, err| {
                d.child(banner(
                    Tone::Danger,
                    IconName::CircleAlert,
                    None,
                    err.clone(),
                    cx,
                ))
            })
            // 底部密钥存储安全提示信息条
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(icon_badge(IconName::ShieldCheck, ui.primary, 22.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(11.))
                            .text_color(ui.text_muted)
                            .child(t!("cloud.account.credentialHint")),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn validates_project_id_and_gcp_sa_json_rules() {
        assert!(validate_project_id("my-gcp-project_01").is_ok());
        assert!(validate_project_id("bad/project").is_err());
        assert!(validate_project_id("bad project").is_err());

        assert!(validate_gcp_sa_json("{not-json", "p1").is_err());
        assert!(validate_gcp_sa_json(r#"{"private_key":"k"}"#, "p1").is_err());
        let no_proj_json = serde_json::json!({
            "client_email": "ops@proj.iam.gserviceaccount.com",
            "private_key": "-----BEGIN PRIVATE KEY-----\nABC\n-----END PRIVATE KEY-----\n"
        })
        .to_string();
        assert!(validate_gcp_sa_json(&no_proj_json, "").is_err());
        assert!(validate_gcp_sa_json(&no_proj_json, "override-proj").is_ok());
    }

    #[::core::prelude::v1::test]
    fn execute_credential_request_attaches_stored_secret_when_extra_changed() {
        let core = ops_core::Core::open_temp("account-dlg-cred-req").unwrap();
        let acc = ops_cloud::service::create_account(
            &core.db,
            AccountInput {
                provider: ProviderKind::Azure,
                name: "az-test".into(),
                access_key_id: String::new(),
                access_key_secret: Some("AZ_SECRET_ORIG".into()),
                extra: serde_json::json!({
                    "tenant_id": "t1",
                    "subscription_id": "s1",
                    "client_id": "c1"
                }),
                regions: vec!["eastus".into()],
                env: "test".into(),
                read_only: false,
                enabled: true,
                auto_sync_minutes: 0,
            },
        )
        .unwrap();

        let req = CredentialRequest::EditWithUpdatedExtra {
            account_id: acc.id.clone(),
            input: AccountInput {
                provider: ProviderKind::Azure,
                name: "az-test".into(),
                access_key_id: String::new(),
                access_key_secret: None,
                extra: serde_json::json!({
                    "tenant_id": "t2",
                    "subscription_id": "s1",
                    "client_id": "c1"
                }),
                regions: vec!["eastus".into()],
                env: "test".into(),
                read_only: false,
                enabled: true,
                auto_sync_minutes: 0,
            },
        };

        let captured = AccountDialog::execute_credential_request(
            &core.db,
            req,
            |_, _| unreachable!("不应走 StoredAccount"),
            |inp| {
                assert_eq!(inp.extra_str("tenant_id"), Some("t2"));
                assert_eq!(inp.access_key_secret.as_deref(), Some("AZ_SECRET_ORIG"));
                Ok("verified".to_string())
            },
        )
        .unwrap();
        assert_eq!(captured, "verified");
    }
}
