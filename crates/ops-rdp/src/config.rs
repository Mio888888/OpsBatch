use ironrdp::connector::{BitmapConfig, Config, Credentials, DesktopSize};
use ironrdp::pdu::gcc::{ClientEarlyCapabilityFlags, KeyboardType};
use ironrdp::pdu::rdp::capability_sets::{client_codecs_capabilities, MajorPlatformType};
use ironrdp::pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};

use super::types::{RdpConnectionOptions, RdpCredentials, RdpTransportMode};

pub(super) fn build_ironrdp_config(
    options: &RdpConnectionOptions,
    credentials: &RdpCredentials,
) -> Result<Config, String> {
    let enable_graphics_pipeline = options.transport_mode == RdpTransportMode::H264Direct;
    let client_early_capability_flags = if enable_graphics_pipeline {
        ClientEarlyCapabilityFlags::SUPPORT_DYN_VC_GFX_PROTOCOL
    } else {
        ClientEarlyCapabilityFlags::empty()
    };

    let enable_credssp = true;
    // 仅在启用 CredSSP 且用户名与密码均非空时开启 autologon，避免盲目透传空凭据自动登录。
    let autologon = enable_credssp
        && !credentials.username.trim().is_empty()
        && !credentials.password.is_empty();

    Ok(Config {
        credentials: Credentials::UsernamePassword {
            username: credentials.username.clone(),
            password: credentials.password.clone(),
        },
        domain: options.domain.clone(),
        enable_tls: true,
        enable_credssp,
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize {
            width: options.width,
            height: options.height,
        },
        bitmap: Some(BitmapConfig {
            lossy_compression: false,
            color_depth: 32,
            codecs: client_codecs_capabilities(&[])?,
        }),
        client_build: 0,
        client_name: "OpsBatch".to_string(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
        platform: current_platform_type(),
        enable_server_pointer: false,
        request_data: None,
        autologon,
        enable_audio_playback: options.enable_audio,
        disable_video_optimizations: !enable_graphics_pipeline,
        compression_type: Some(CompressionType::Rdp61),
        pointer_software_rendering: true,
        multitransport_flags: None,
        // Full-window drag stays on (the original disabled it): with it off Windows only redraws an outline while a
        // window is dragged, which reads as "the window does not follow the mouse".
        performance_flags: PerformanceFlags::DISABLE_WALLPAPER
            | PerformanceFlags::DISABLE_MENUANIMATIONS
            | PerformanceFlags::DISABLE_THEMING
            | PerformanceFlags::DISABLE_CURSOR_SHADOW
            | PerformanceFlags::DISABLE_CURSORSETTINGS
            | PerformanceFlags::ENABLE_FONT_SMOOTHING,
        desktop_scale_factor: 0,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        client_early_capability_flags,
        enable_graphics_pipeline,
    })
}

fn current_platform_type() -> MajorPlatformType {
    #[cfg(target_os = "windows")]
    {
        MajorPlatformType::WINDOWS
    }
    #[cfg(target_os = "macos")]
    {
        MajorPlatformType::MACINTOSH
    }
    #[cfg(target_os = "ios")]
    {
        MajorPlatformType::IOS
    }
    #[cfg(target_os = "android")]
    {
        MajorPlatformType::ANDROID
    }
    #[cfg(all(
        not(target_os = "windows"),
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(target_os = "android")
    ))]
    {
        MajorPlatformType::UNIX
    }
}
