//! Software H.264 decoding for the `H264Direct` transport (EGFX AVC420 / RDPEVOR). The original sent the encoded
//! samples to a browser through WebRTC; here they are decoded with openh264 and handed to the UI as RGBA frames.

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use super::frame::{encode_frame_header, FRAME_HEADER_LEN};
#[cfg(test)]
use super::types::RdpBitmapFrame;
use super::types::{RdpEncodedVideoCodec, RdpEncodedVideoFrame};

const START_CODE: [u8; 4] = [0, 0, 0, 1];
/// 解码线程输入队列有界上限，防慢解码时编码帧无限堆积导致 OOM。
const H264_DECODE_QUEUE_CAPACITY: usize = 64;
/// 发往 UI 的 FrameChannel 积压上限，慢 UI 时暂停发帧并保留 diff 基线防 OOM。
pub(super) const MAX_UI_FRAME_BACKLOG: usize = 32;

/// 解码写入复用缓冲区后借出的单帧画面切片：`(width, height, rgba_slice)`。
pub(super) type DecodedRgbaFrame<'a> = (u16, u16, &'a [u8]);

pub(super) struct H264Decoder {
    decoder: Option<Decoder>,
    /// 复用 RGBA 像素解码缓冲区，避免每帧重新分配与零初始化整屏内存。
    rgba_scratch: Vec<u8>,
    /// 复用 AVC->AnnexB 转换缓冲区，减少每帧编码数据堆分配。
    annex_b_scratch: Vec<u8>,
}

impl H264Decoder {
    pub(super) fn new() -> Self {
        Self {
            decoder: None,
            rgba_scratch: Vec::new(),
            annex_b_scratch: Vec::new(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.decoder = None;
    }

    fn prepare_annex_b<'a>(
        annex_b_scratch: &'a mut Vec<u8>,
        frame: &'a RdpEncodedVideoFrame,
    ) -> Result<&'a [u8], String> {
        match frame.codec {
            RdpEncodedVideoCodec::H264AnnexB => Ok(&frame.bytes),
            RdpEncodedVideoCodec::H264AvcLengthPrefixed => {
                avc_to_annex_b_into(&frame.bytes, annex_b_scratch)?;
                Ok(annex_b_scratch.as_slice())
            }
        }
    }

    /// 仅推进 H.264 参考帧状态，跳过 YUV→RGBA 转换与大块 RGBA 缓冲分配（用于积压丢帧）。
    pub(super) fn decode_skip_rgba(&mut self, frame: &RdpEncodedVideoFrame) -> Result<(), String> {
        let annex_b = Self::prepare_annex_b(&mut self.annex_b_scratch, frame)?;
        if self.decoder.is_none() {
            self.decoder =
                Some(Decoder::new().map_err(|e| format!("初始化 H.264 解码器失败: {e}"))?);
        }
        let decoder = self.decoder.as_mut().expect("just created");
        decoder
            .decode(annex_b)
            .map_err(|e| format!("H.264 解码失败: {e}"))?;
        Ok(())
    }

    /// 解码一帧并写入复用缓冲区，返回 `(width, height, rgba_slice)`，零整屏中间克隆。
    pub(super) fn decode_into_scratch(
        &mut self,
        frame: &RdpEncodedVideoFrame,
    ) -> Result<Option<DecodedRgbaFrame<'_>>, String> {
        let annex_b = Self::prepare_annex_b(&mut self.annex_b_scratch, frame)?;
        if self.decoder.is_none() {
            self.decoder =
                Some(Decoder::new().map_err(|e| format!("初始化 H.264 解码器失败: {e}"))?);
        }
        let decoder = self.decoder.as_mut().expect("just created");
        let Some(yuv) = decoder
            .decode(annex_b)
            .map_err(|e| format!("H.264 解码失败: {e}"))?
        else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let (width, height) = u32::try_from(w)
            .ok()
            .zip(u32::try_from(h).ok())
            .and_then(|(w, h)| super::validate_desktop_dimensions(w, h))
            .ok_or_else(|| format!("H.264 画面分辨率非法或超限: {w}x{h}"))?;
        let rgba_len = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|px| px.checked_mul(4))
            .ok_or("H.264 RGBA 缓冲大小溢出")?;
        if self.rgba_scratch.len() != rgba_len {
            self.rgba_scratch.resize(rgba_len, 0);
        }
        yuv.write_rgba8(&mut self.rgba_scratch);
        Ok(Some((width, height, &self.rgba_scratch)))
    }
}

/// What changed between the last frame handed to the UI and a new decoded frame: only that rectangle is sent, so a
/// mostly static desktop no longer pushes (and the UI no longer copies) a full RGBA frame 30-60 times a second.
#[derive(Default)]
pub(super) struct DiffState {
    width: u16,
    height: u16,
    rgba: Vec<u8>,
}

impl DiffState {
    pub(super) fn reset(&mut self) {
        self.width = 0;
        self.height = 0;
        self.rgba.clear();
    }

    /// 计算与上一帧的变化边界，直接构造带 16B 帧头的消息，彻底消除 `copy_within` 整帧搬移与冗余拷贝。
    pub(super) fn diff_to_message(
        &mut self,
        width: u16,
        height: u16,
        rgba: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        const BPP: usize = 4;
        let (w, h) = (usize::from(width), usize::from(height));
        let full_len = w * h * BPP;
        if rgba.len() != full_len {
            return Err(format!(
                "H.264 RGBA 帧长度不匹配: expected={}, actual={}",
                full_len,
                rgba.len()
            ));
        }
        if self.width != width || self.height != height || self.rgba.len() != full_len {
            self.width = width;
            self.height = height;
            self.rgba.clear();
            self.rgba.extend_from_slice(rgba);
            let rgba_len_u32 =
                u32::try_from(full_len).map_err(|_| "RDP framebuffer 更新区域过大".to_string())?;
            let header = encode_frame_header(width, height, 0, 0, width, height, rgba_len_u32);
            let mut message = Vec::with_capacity(FRAME_HEADER_LEN + full_len);
            message.extend_from_slice(&header);
            message.extend_from_slice(rgba);
            return Ok(Some(message));
        }
        let stride = w * BPP;
        let top = (0..h).find(|&y| {
            let range = y * stride..(y + 1) * stride;
            self.rgba[range.clone()] != rgba[range]
        });
        let Some(top) = top else {
            return Ok(None);
        };
        let bottom = (top..h)
            .rev()
            .find(|&y| {
                let range = y * stride..(y + 1) * stride;
                self.rgba[range.clone()] != rgba[range]
            })
            .unwrap_or(top);
        let (mut left, mut right) = (w, 0usize);
        for y in top..=bottom {
            if left == 0 && right + 1 == w {
                break;
            }
            let range = y * stride..(y + 1) * stride;
            let (old, new) = (&self.rgba[range.clone()], &rgba[range]);
            if old == new {
                continue;
            }
            let (old_px, _) = old.as_chunks::<BPP>();
            let (new_px, _) = new.as_chunks::<BPP>();
            // 仅扫描仍可能扩展 [left, right] 脏矩形的外围前缀与后缀像素。
            if left > 0 {
                if let Some(first) = (0..left).find(|&x| old_px[x] != new_px[x]) {
                    left = first;
                }
            }
            if right + 1 < w {
                let r_start = if y == top { right } else { right + 1 };
                if let Some(last) = (r_start..w).rev().find(|&x| old_px[x] != new_px[x]) {
                    right = last;
                }
            }
        }
        let (rw, rh) = (right - left + 1, bottom - top + 1);
        let region_len = rw * rh * BPP;
        let region_len_u32 =
            u32::try_from(region_len).map_err(|_| "RDP framebuffer 更新区域过大".to_string())?;
        let header = encode_frame_header(
            width,
            height,
            left as u16,
            top as u16,
            rw as u16,
            rh as u16,
            region_len_u32,
        );
        let mut message = Vec::with_capacity(FRAME_HEADER_LEN + region_len);
        message.extend_from_slice(&header);
        for y in top..=bottom {
            let range = y * stride + left * BPP..y * stride + (right + 1) * BPP;
            message.extend_from_slice(&rgba[range.clone()]);
            self.rgba[range.clone()].copy_from_slice(&rgba[range]);
        }
        Ok(Some(message))
    }

    /// The changed region of `frame` (the whole frame when the size changed or nothing was sent yet), or `None`
    /// when it is identical to the last one. The state then holds `frame`.
    #[cfg(test)]
    pub(super) fn diff(&mut self, frame: RdpBitmapFrame) -> Option<RdpBitmapFrame> {
        const BPP: usize = 4;
        let (w, h) = (usize::from(frame.width), usize::from(frame.height));
        if self.width != frame.width
            || self.height != frame.height
            || self.rgba.len() != frame.rgba.len()
            || frame.rgba.len() != w * h * BPP
        {
            self.width = frame.width;
            self.height = frame.height;
            self.rgba = frame.rgba.clone();
            return Some(frame);
        }
        let stride = w * BPP;
        let row = |_: &[u8], y: usize| y * stride..(y + 1) * stride;
        let top =
            (0..h).find(|&y| self.rgba[row(&self.rgba, y)] != frame.rgba[row(&frame.rgba, y)])?;
        let bottom = (top..h)
            .rev()
            .find(|&y| self.rgba[row(&self.rgba, y)] != frame.rgba[row(&frame.rgba, y)])
            .unwrap_or(top);
        let (mut left, mut right) = (w, 0usize);
        for y in top..=bottom {
            if left == 0 && right + 1 == w {
                break;
            }
            let (old, new) = (
                &self.rgba[row(&self.rgba, y)],
                &frame.rgba[row(&frame.rgba, y)],
            );
            if old == new {
                continue;
            }
            let (old_px, _) = old.as_chunks::<BPP>();
            let (new_px, _) = new.as_chunks::<BPP>();
            if left > 0 {
                if let Some(first) = (0..left).find(|&x| old_px[x] != new_px[x]) {
                    left = first;
                }
            }
            if right + 1 < w {
                let r_start = if y == top { right } else { right + 1 };
                if let Some(last) = (r_start..w).rev().find(|&x| old_px[x] != new_px[x]) {
                    right = last;
                }
            }
        }
        let (rw, rh) = (right - left + 1, bottom - top + 1);
        let mut region = Vec::with_capacity(FRAME_HEADER_LEN + rw * rh * BPP);
        for y in top..=bottom {
            let range = y * stride + left * BPP..y * stride + (right + 1) * BPP;
            region.extend_from_slice(&frame.rgba[range.clone()]);
            self.rgba[range.clone()].copy_from_slice(&frame.rgba[range]);
        }
        Some(RdpBitmapFrame {
            session_id: frame.session_id,
            surface_id: frame.surface_id,
            width: frame.width,
            height: frame.height,
            x: left as u16,
            y: top as u16,
            region_width: rw as u16,
            region_height: rh as u16,
            header_prefixed: false,
            rgba: region,
        })
    }
}

#[derive(Default)]
pub(super) struct H264Counters {
    /// encoded samples handed to the decoder
    pub submitted: AtomicU64,
    /// regions sent to the UI and their bytes
    pub sent: AtomicU64,
    pub sent_bytes: AtomicU64,
}

enum H264Command {
    Frame(RdpEncodedVideoFrame),
    Reset,
}

/// Decoding happens on its own thread so a slow frame never delays reading the network or sending input. Samples are
/// decoded in order; when several are waiting, intermediate dropped frames skip YUV→RGBA conversion and only the
/// newest picture is converted and sent.
pub(super) struct H264Pipeline {
    tx: mpsc::SyncSender<H264Command>,
    pub counters: Arc<H264Counters>,
    error: Arc<Mutex<Option<String>>>,
    /// 队列满时作为无损兜底重置信号，避免 ResetGraphics 时丢失重置。
    reset_pending: Arc<std::sync::atomic::AtomicBool>,
}

impl H264Pipeline {
    pub(super) fn spawn(frames: super::FrameChannel) -> Self {
        let (tx, rx) = mpsc::sync_channel::<H264Command>(H264_DECODE_QUEUE_CAPACITY);
        let counters = Arc::new(H264Counters::default());
        let error = Arc::new(Mutex::new(None));
        let reset_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (c, e, r) = (counters.clone(), error.clone(), reset_pending.clone());
        std::thread::Builder::new()
            .name("rdp-h264".into())
            .spawn(move || {
                let mut decoder = H264Decoder::new();
                let mut diff = DiffState::default();
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    while let Ok(next) = rx.try_recv() {
                        batch.push(next);
                    }

                    // 找到本批最后一个有效视频帧下标：若出现 Reset 或积压重置信号，重置前的帧全部跳过转换。
                    let last_frame_idx = batch
                        .iter()
                        .rposition(|cmd| matches!(cmd, H264Command::Frame(_)));
                    let last_reset_idx = batch
                        .iter()
                        .rposition(|cmd| matches!(cmd, H264Command::Reset));
                    let force_reset = r.swap(false, Ordering::AcqRel);
                    let start_idx = last_reset_idx.unwrap_or(0);
                    if last_reset_idx.is_some() || force_reset {
                        decoder.reset();
                        diff.reset();
                    }

                    let mut latest: Option<(u16, u16)> = None;
                    let ui_overloaded = frames.len() >= MAX_UI_FRAME_BACKLOG;
                    for (idx, cmd) in batch.into_iter().enumerate().skip(start_idx) {
                        let H264Command::Frame(sample) = cmd else {
                            continue;
                        };
                        let should_convert = !ui_overloaded && last_frame_idx == Some(idx);
                        if should_convert {
                            match decoder.decode_into_scratch(&sample) {
                                Ok(Some((w, h, _))) => latest = Some((w, h)),
                                Ok(None) => {}
                                Err(error) => {
                                    *e.lock().unwrap() = Some(error);
                                    return;
                                }
                            }
                        } else if let Err(error) = decoder.decode_skip_rgba(&sample) {
                            *e.lock().unwrap() = Some(error);
                            return;
                        }
                    }

                    let Some((w, h)) = latest else {
                        continue;
                    };
                    match diff.diff_to_message(w, h, &decoder.rgba_scratch) {
                        Ok(Some(message)) => {
                            c.sent.fetch_add(1, Ordering::Relaxed);
                            c.sent_bytes
                                .fetch_add(message.len() as u64, Ordering::Relaxed);
                            if frames.send(message).is_err() {
                                return;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            *e.lock().unwrap() = Some(error);
                            return;
                        }
                    }
                }
            })
            .expect("spawn the H.264 decoder thread");
        Self {
            tx,
            counters,
            error,
            reset_pending,
        }
    }

    pub(super) fn submit(&self, frame: RdpEncodedVideoFrame) -> Result<(), String> {
        self.counters.submitted.fetch_add(1, Ordering::Relaxed);
        match self.tx.try_send(H264Command::Frame(frame)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                // 有界队列已满，丢弃以避免慢消费 OOM
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => Err(self
                .take_error()
                .unwrap_or_else(|| "H.264 解码线程已退出".to_string())),
        }
    }

    pub(super) fn reset(&self) {
        if self.tx.try_send(H264Command::Reset).is_err() {
            self.reset_pending.store(true, Ordering::Release);
        }
    }

    pub(super) fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }
}

/// Replace 4-byte big-endian NAL length prefixes by Annex-B start codes into a reusable buffer.
fn avc_to_annex_b_into(data: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    let needed = data.len() + 8;
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }
    let mut pos = 0;
    while pos < data.len() {
        let header = data.get(pos..pos + 4).ok_or("AVC 样本长度前缀被截断")?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        pos += 4;
        let nal = data.get(pos..pos + len).ok_or("AVC NAL 长度超出样本")?;
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(nal);
        pos += len;
    }
    Ok(())
}

/// Replace 4-byte big-endian NAL length prefixes by Annex-B start codes.
#[cfg(test)]
pub(super) fn avc_to_annex_b(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    avc_to_annex_b_into(data, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(w: u16, h: u16, f: impl Fn(usize, usize) -> [u8; 4]) -> RdpBitmapFrame {
        let mut rgba = Vec::new();
        for y in 0..usize::from(h) {
            for x in 0..usize::from(w) {
                rgba.extend_from_slice(&f(x, y));
            }
        }
        RdpBitmapFrame {
            session_id: "s".into(),
            surface_id: 0,
            width: w,
            height: h,
            x: 0,
            y: 0,
            region_width: w,
            region_height: h,
            header_prefixed: false,
            rgba,
        }
    }

    #[test]
    fn only_the_changed_rectangle_is_sent() {
        let mut diff = DiffState::default();
        let base = |x: usize, y: usize| [x as u8, y as u8, 7, 255];
        let first = diff
            .diff(picture(16, 12, base))
            .expect("the first picture is sent whole");
        assert_eq!(
            (first.x, first.y, first.region_width, first.region_height),
            (0, 0, 16, 12)
        );
        assert!(
            diff.diff(picture(16, 12, base)).is_none(),
            "an identical picture sends nothing"
        );
        // two pixels differ: (3, 2) and (9, 6)
        let changed = |x: usize, y: usize| {
            if (x, y) == (3, 2) || (x, y) == (9, 6) {
                [1, 2, 3, 255]
            } else {
                base(x, y)
            }
        };
        let region = diff.diff(picture(16, 12, changed)).expect("changed");
        assert_eq!(
            (
                region.x,
                region.y,
                region.region_width,
                region.region_height
            ),
            (3, 2, 7, 5)
        );
        assert_eq!(region.rgba.len(), 7 * 5 * 4);
        assert_eq!(
            &region.rgba[0..4],
            &[1, 2, 3, 255],
            "top-left of the region is the first changed pixel"
        );
        assert_eq!(
            &region.rgba[(4 * 7 + 6) * 4..(4 * 7 + 6) * 4 + 4],
            &[1, 2, 3, 255],
            "bottom-right is the second"
        );
        // the state followed: the same picture again is now identical
        assert!(diff.diff(picture(16, 12, changed)).is_none());
        // a different size is sent whole again
        let resized = diff.diff(picture(8, 8, base)).unwrap();
        assert_eq!((resized.region_width, resized.region_height), (8, 8));
        // reset forces next frame to be sent whole even for same dimensions
        diff.reset();
        let after_reset = diff.diff(picture(8, 8, base)).unwrap();
        assert_eq!(
            (after_reset.region_width, after_reset.region_height),
            (8, 8)
        );
    }

    #[test]
    fn diff_to_message_produces_valid_frame_payload_without_full_copy() {
        let mut diff = DiffState::default();
        let base_pic = picture(16, 12, |x, y| [x as u8, y as u8, 7, 255]);
        let msg1 = diff
            .diff_to_message(16, 12, &base_pic.rgba)
            .unwrap()
            .expect("first frame emits full");
        let f1 = crate::frame::decode_frame_payload(&msg1).unwrap();
        assert_eq!(
            (
                f1.width,
                f1.height,
                f1.x,
                f1.y,
                f1.region_width,
                f1.region_height
            ),
            (16, 12, 0, 0, 16, 12)
        );
        assert!(diff
            .diff_to_message(16, 12, &base_pic.rgba)
            .unwrap()
            .is_none());

        let changed_pic = picture(16, 12, |x, y| {
            if (x, y) == (3, 2) || (x, y) == (9, 6) {
                [1, 2, 3, 255]
            } else {
                [x as u8, y as u8, 7, 255]
            }
        });
        let msg2 = diff
            .diff_to_message(16, 12, &changed_pic.rgba)
            .unwrap()
            .expect("changed frame emits sub-rect");
        let f2 = crate::frame::decode_frame_payload(&msg2).unwrap();
        assert_eq!(
            (f2.x, f2.y, f2.region_width, f2.region_height),
            (3, 2, 7, 5)
        );
        assert_eq!(&f2.rgba[0..4], &[1, 2, 3, 255]);
        assert_eq!(
            &f2.rgba[(4 * 7 + 6) * 4..(4 * 7 + 6) * 4 + 4],
            &[1, 2, 3, 255]
        );
    }

    #[test]
    fn length_prefixes_become_start_codes() {
        let data = [0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 1, 0x68];
        assert_eq!(
            avc_to_annex_b(&data).unwrap(),
            vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68]
        );
        assert!(avc_to_annex_b(&[0, 0, 0, 9, 1]).is_err());
        assert!(avc_to_annex_b(&[0, 0]).is_err());
        assert!(avc_to_annex_b(&[]).unwrap().is_empty());
    }
}
