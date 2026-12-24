use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ironrdp_egfx::client::{
    BitmapUpdate, EncodedAvc420Frame, GraphicsPipelineClient, GraphicsPipelineHandler, Surface,
};
use ironrdp_egfx::pdu::{
    CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitiesV10Flags,
    CapabilitiesV81Flags, CapabilitiesV8Flags, CapabilitySet, GfxPdu,
};
use tokio::sync::mpsc;

use super::frame::FRAME_HEADER_LEN;
use super::types::{RdpBitmapFrame, RdpEncodedVideoCodec, RdpEncodedVideoFrame, RdpStatusDetail};

const EGFX_ENCODED_CHANNEL_CAPACITY: usize = 64;
const EGFX_BITMAP_CHANNEL_CAPACITY: usize = 64;
const EGFX_STATUS_CHANNEL_CAPACITY: usize = 16;

/// 最新桌面分辨率单槽通道：满时覆盖旧值而非丢弃新值，避免 ResetGraphics 变更丢失。
#[derive(Clone)]
pub(super) struct LatestResizeSender(Arc<Mutex<Option<(u16, u16)>>>);

impl LatestResizeSender {
    fn send(&self, dims: (u16, u16)) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(dims);
    }
}

pub(super) struct LatestResizeReceiver(Arc<Mutex<Option<(u16, u16)>>>);

impl LatestResizeReceiver {
    pub(super) fn try_recv(&mut self) -> Result<(u16, u16), ()> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or(())
    }
}

fn latest_resize_channel() -> (LatestResizeSender, LatestResizeReceiver) {
    let slot = Arc::new(Mutex::new(None));
    (LatestResizeSender(slot.clone()), LatestResizeReceiver(slot))
}

pub(super) struct RdpEgfxBridge {
    session_id: String,
    encoded_tx: mpsc::Sender<RdpEncodedVideoFrame>,
    bitmap_tx: mpsc::Sender<RdpBitmapFrame>,
    status_tx: mpsc::Sender<RdpStatusDetail>,
    resize_tx: LatestResizeSender,
    surfaces: HashMap<u16, EgfxSurfaceState>,
    desktop_width: u16,
    desktop_height: u16,
    h264_unavailable_reported: bool,
}

#[derive(Debug, Clone, Copy)]
struct EgfxSurfaceState {
    width: u16,
    height: u16,
    origin_x: u16,
    origin_y: u16,
    mapped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EgfxCapabilityDiagnostics {
    pub(super) avc420: bool,
    pub(super) avc444: bool,
    pub(super) small_cache: bool,
    pub(super) thin_client: bool,
}

pub(super) fn egfx_capability_diagnostics(caps: &CapabilitySet) -> EgfxCapabilityDiagnostics {
    match caps {
        CapabilitySet::V8 { flags } => EgfxCapabilityDiagnostics {
            avc420: false,
            avc444: false,
            small_cache: flags.contains(CapabilitiesV8Flags::SMALL_CACHE),
            thin_client: flags.contains(CapabilitiesV8Flags::THIN_CLIENT),
        },
        CapabilitySet::V8_1 { flags } => EgfxCapabilityDiagnostics {
            avc420: flags.contains(CapabilitiesV81Flags::AVC420_ENABLED),
            avc444: false,
            small_cache: flags.contains(CapabilitiesV81Flags::SMALL_CACHE),
            thin_client: flags.contains(CapabilitiesV81Flags::THIN_CLIENT),
        },
        CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
            let avc_enabled = !flags.contains(CapabilitiesV10Flags::AVC_DISABLED);
            EgfxCapabilityDiagnostics {
                avc420: avc_enabled,
                avc444: avc_enabled,
                small_cache: flags.contains(CapabilitiesV10Flags::SMALL_CACHE),
                thin_client: false,
            }
        }
        CapabilitySet::V10_1 => EgfxCapabilityDiagnostics {
            avc420: true,
            avc444: true,
            small_cache: false,
            thin_client: false,
        },
        CapabilitySet::V10_3 { flags } => {
            let avc_enabled = !flags.contains(CapabilitiesV103Flags::AVC_DISABLED);
            EgfxCapabilityDiagnostics {
                avc420: avc_enabled,
                avc444: avc_enabled,
                small_cache: false,
                thin_client: flags.contains(CapabilitiesV103Flags::AVC_THIN_CLIENT),
            }
        }
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => {
            let avc_enabled = !flags.contains(CapabilitiesV104Flags::AVC_DISABLED);
            EgfxCapabilityDiagnostics {
                avc420: avc_enabled,
                avc444: avc_enabled,
                small_cache: flags.contains(CapabilitiesV104Flags::SMALL_CACHE),
                thin_client: flags.contains(CapabilitiesV104Flags::AVC_THIN_CLIENT),
            }
        }
        CapabilitySet::V10_7 { flags } => {
            let avc_enabled = !flags.contains(CapabilitiesV107Flags::AVC_DISABLED);
            EgfxCapabilityDiagnostics {
                avc420: avc_enabled,
                avc444: avc_enabled,
                small_cache: flags.contains(CapabilitiesV107Flags::SMALL_CACHE),
                thin_client: flags.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT),
            }
        }
    }
}

impl RdpEgfxBridge {
    /// 构建图形管道客户端并返回多条有界输出 channel。返回的不是 Self（含外部类型
    /// GraphicsPipelineClient），故抑制 new_should_return Self。
    #[allow(clippy::new_ret_no_self, clippy::type_complexity)]
    pub(super) fn new(
        session_id: String,
    ) -> (
        GraphicsPipelineClient,
        mpsc::Receiver<RdpEncodedVideoFrame>,
        mpsc::Receiver<RdpBitmapFrame>,
        mpsc::Receiver<RdpStatusDetail>,
        LatestResizeReceiver,
    ) {
        let (encoded_tx, encoded_rx) = mpsc::channel(EGFX_ENCODED_CHANNEL_CAPACITY);
        let (bitmap_tx, bitmap_rx) = mpsc::channel(EGFX_BITMAP_CHANNEL_CAPACITY);
        let (status_tx, status_rx) = mpsc::channel(EGFX_STATUS_CHANNEL_CAPACITY);
        let (resize_tx, resize_rx) = latest_resize_channel();
        let handler = Self {
            session_id,
            encoded_tx,
            bitmap_tx,
            status_tx,
            resize_tx,
            surfaces: HashMap::new(),
            desktop_width: 0,
            desktop_height: 0,
            h264_unavailable_reported: false,
        };
        let client = GraphicsPipelineClient::new(Box::new(handler), None);

        (client, encoded_rx, bitmap_rx, status_rx, resize_rx)
    }

    #[cfg(test)]
    pub(super) fn new_for_tests(
        session_id: String,
        bitmap_tx: mpsc::Sender<RdpBitmapFrame>,
    ) -> (Self, LatestResizeReceiver) {
        let (encoded_tx, _) = mpsc::channel(EGFX_ENCODED_CHANNEL_CAPACITY);
        let (status_tx, _) = mpsc::channel(EGFX_STATUS_CHANNEL_CAPACITY);
        let (resize_tx, resize_rx) = latest_resize_channel();
        (
            Self {
                session_id,
                encoded_tx,
                bitmap_tx,
                status_tx,
                resize_tx,
                surfaces: HashMap::new(),
                desktop_width: 0,
                desktop_height: 0,
                h264_unavailable_reported: false,
            },
            resize_rx,
        )
    }

    fn timestamp_ms(frame: &EncodedAvc420Frame) -> u64 {
        frame.timestamp_ms.unwrap_or(0)
    }
}

impl GraphicsPipelineHandler for RdpEgfxBridge {
    fn capabilities(&self) -> Vec<CapabilitySet> {
        vec![
            CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::SMALL_CACHE,
            },
            CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::SMALL_CACHE | CapabilitiesV81Flags::AVC420_ENABLED,
            },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::SMALL_CACHE,
            },
        ]
    }

    fn wants_encoded_avc420(&self) -> bool {
        true
    }

    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        let diagnostics = egfx_capability_diagnostics(caps);
        if !diagnostics.avc420 && !diagnostics.avc444 && !self.h264_unavailable_reported {
            self.h264_unavailable_reported = true;
            let _ = self
                .status_tx
                .try_send(RdpStatusDetail::H264DirectUnavailable {
                    reason: "Windows RDPGFX 未协商 AVC/H.264，服务端正在发送 ClearCodec/bitmap。"
                        .to_string(),
                });
        }
    }

    fn on_reset_graphics(&mut self, width: u32, height: u32) {
        self.surfaces.clear();
        let Some((w, h)) = super::validate_desktop_dimensions(width, height) else {
            self.desktop_width = 0;
            self.desktop_height = 0;
            eprintln!(
                "[RDP][backend][{}] egfx_reset_graphics_rejected width={} height={}",
                self.session_id, width, height
            );
            return;
        };
        self.desktop_width = w;
        self.desktop_height = h;
        self.resize_tx.send((w, h));
    }

    fn on_surface_created(&mut self, surface: &Surface) {
        self.surfaces.insert(
            surface.id,
            EgfxSurfaceState {
                width: surface.width,
                height: surface.height,
                origin_x: u16::try_from(surface.output_origin_x).unwrap_or(u16::MAX),
                origin_y: u16::try_from(surface.output_origin_y).unwrap_or(u16::MAX),
                mapped: surface.is_mapped,
            },
        );
    }

    fn on_surface_deleted(&mut self, surface_id: u16) {
        self.surfaces.remove(&surface_id);
    }

    fn on_surface_mapped(&mut self, surface_id: u16, origin_x: u32, origin_y: u32) {
        if let Some(surface) = self.surfaces.get_mut(&surface_id) {
            surface.origin_x = u16::try_from(origin_x).unwrap_or(u16::MAX);
            surface.origin_y = u16::try_from(origin_y).unwrap_or(u16::MAX);
            surface.mapped = true;
        }
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        let Some(surface) = self.surfaces.get(&update.surface_id).copied() else {
            return;
        };
        if !surface.mapped || update.width == 0 || update.height == 0 {
            return;
        }

        let x = surface
            .origin_x
            .saturating_add(update.destination_rectangle.left);
        let y = surface
            .origin_y
            .saturating_add(update.destination_rectangle.top);
        let width = self
            .desktop_width
            .max(surface.origin_x.saturating_add(surface.width));
        let height = self
            .desktop_height
            .max(surface.origin_y.saturating_add(surface.height));
        if u32::from(x) + u32::from(update.width) > u32::from(width)
            || u32::from(y) + u32::from(update.height) > u32::from(height)
        {
            return;
        }
        let Ok(rgba_len_u32) = u32::try_from(update.data.len()) else {
            return;
        };
        let header = super::frame::encode_frame_header(
            width,
            height,
            x,
            y,
            update.width,
            update.height,
            rgba_len_u32,
        );
        // 直接在缓冲区前 16 字节写入帧头并紧密拼接像素，后续 build_region_frame_message_owned 零拷贝返回。
        let mut rgba = Vec::with_capacity(FRAME_HEADER_LEN + update.data.len());
        rgba.extend_from_slice(&header);
        rgba.extend_from_slice(&update.data);
        let _ = self.bitmap_tx.try_send(RdpBitmapFrame {
            session_id: self.session_id.clone(),
            surface_id: update.surface_id,
            width,
            height,
            x,
            y,
            region_width: update.width,
            region_height: update.height,
            header_prefixed: true,
            rgba,
        });
    }

    fn on_encoded_avc420(&mut self, frame: &EncodedAvc420Frame) {
        let dest = &frame.destination_rectangle;
        let dest_w = dest.right.saturating_sub(dest.left);
        let dest_h = dest.bottom.saturating_sub(dest.top);
        let destination_rect = (dest_w > 0 && dest_h > 0).then_some(super::types::RectRegion {
            x: dest.left,
            y: dest.top,
            width: dest_w,
            height: dest_h,
        });
        let _ = self.encoded_tx.try_send(RdpEncodedVideoFrame {
            session_id: self.session_id.clone(),
            codec: RdpEncodedVideoCodec::H264AvcLengthPrefixed,
            frame_id: frame.frame_id.unwrap_or(0),
            timestamp_ms: Self::timestamp_ms(frame),
            is_keyframe: false,
            destination_rect,
            bytes: frame.data.clone(),
        });
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {}

    fn on_unhandled_pdu(&mut self, _pdu: &GfxPdu) {}

    fn on_close(&mut self) {
        self.surfaces.clear();
    }
}
