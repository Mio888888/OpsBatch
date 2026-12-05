use std::borrow::Cow;
use std::fmt;
use std::num::NonZero;
use std::time::{Duration, Instant};

use ironrdp::rdpsnd::client::RdpsndClientHandler;
use ironrdp::rdpsnd::pdu::{AudioFormat, PitchPdu, VolumePdu, WaveFormat};
use rodio::buffer::SamplesBuffer;
use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player};

const PCM_CHANNELS: u16 = 2;
const PCM_SAMPLE_RATE: u32 = 44_100;
const PCM_BITS_PER_SAMPLE: u16 = 16;
const PCM_BYTES_PER_SAMPLE: u32 = 2;
/// 音频排队包数上限，防止远端突发推送或音频线程停滞导致内存积压和严重延迟
const MAX_QUEUED_AUDIO_CHUNKS: usize = 32;
/// 打开默认音频输出设备失败后的冷却时间，避免协议循环持续同步探测拖垮帧率
const AUDIO_DEVICE_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

static PCM_FORMATS: [AudioFormat; 1] = [AudioFormat {
    format: WaveFormat::PCM,
    n_channels: PCM_CHANNELS,
    n_samples_per_sec: PCM_SAMPLE_RATE,
    n_avg_bytes_per_sec: PCM_SAMPLE_RATE * PCM_CHANNELS as u32 * PCM_BYTES_PER_SAMPLE,
    n_block_align: PCM_CHANNELS * 2,
    bits_per_sample: PCM_BITS_PER_SAMPLE,
    data: None,
}];

pub(super) struct PcmAudioHandler {
    device_sink: Option<MixerDeviceSink>,
    /// 持久化顺序播放队列（rodio 0.22 中 `Player` 即旧版 `Sink`），保证各音频帧顺序排队播放不互相覆盖。
    player: Option<Player>,
    volume: f32,
    last_open_failure: Option<Instant>,
}

impl fmt::Debug for PcmAudioHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PcmAudioHandler")
            .field("has_device_sink", &self.device_sink.is_some())
            .field("has_player", &self.player.is_some())
            .field("volume", &self.volume)
            .finish()
    }
}

impl PcmAudioHandler {
    pub(super) fn new() -> Self {
        Self {
            device_sink: None,
            player: None,
            volume: 1.0,
            last_open_failure: None,
        }
    }

    fn ensure_player(&mut self) -> Option<&Player> {
        if self.device_sink.is_none() {
            if self
                .last_open_failure
                .is_some_and(|at| at.elapsed() < AUDIO_DEVICE_RETRY_COOLDOWN)
            {
                return None;
            }
            match DeviceSinkBuilder::open_default_sink() {
                Ok(mut sink) => {
                    sink.log_on_drop(false);
                    let player = Player::connect_new(sink.mixer());
                    player.set_volume(self.volume);
                    self.device_sink = Some(sink);
                    self.player = Some(player);
                    self.last_open_failure = None;
                }
                Err(error) => {
                    self.last_open_failure = Some(Instant::now());
                    eprintln!("[RDP] 打开默认音频输出失败，远程声音将被丢弃: {error}");
                    return None;
                }
            }
        } else if self.player.is_none() {
            if let Some(sink) = self.device_sink.as_ref() {
                let player = Player::connect_new(sink.mixer());
                player.set_volume(self.volume);
                self.player = Some(player);
            }
        }
        self.player.as_ref()
    }
}

impl Drop for PcmAudioHandler {
    fn drop(&mut self) {
        if let Some(player) = self.player.take() {
            player.stop();
        }
        self.device_sink = None;
    }
}

impl RdpsndClientHandler for PcmAudioHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &PCM_FORMATS
    }

    fn wave(&mut self, format_no: usize, _ts: u32, data: Cow<'_, [u8]>) {
        if format_no != 0 {
            return;
        }
        let samples = pcm_i16_le_to_f32(&data);
        if samples.is_empty() {
            return;
        }
        let Some(channels) = NonZero::new(PCM_CHANNELS) else {
            return;
        };
        let Some(sample_rate) = NonZero::new(PCM_SAMPLE_RATE) else {
            return;
        };
        let overloaded = {
            let Some(player) = self.ensure_player() else {
                return;
            };
            if player.len() < MAX_QUEUED_AUDIO_CHUNKS {
                player.append(SamplesBuffer::new(channels, sample_rate, samples));
                return;
            }
            true
        };
        if overloaded {
            // `Player::clear()` 内部会阻塞等待音频消费线程，在异步工作线程调用会导致永久死锁；
            // 改用非阻塞 `stop()` 丢弃旧播放器并从当前 mixer 重建新队列。
            if let Some(old_player) = self.player.take() {
                old_player.stop();
            }
            if let Some(rebuilt) = self.ensure_player() {
                rebuilt.append(SamplesBuffer::new(channels, sample_rate, samples));
            }
        }
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        let avg = (f32::from(volume.volume_left) + f32::from(volume.volume_right)) * 0.5;
        let normalized = (avg / f32::from(u16::MAX)).clamp(0.0, 1.0);
        self.volume = normalized;
        if let Some(player) = self.player.as_ref() {
            player.set_volume(normalized);
        }
    }

    fn set_pitch(&mut self, _pitch: PitchPdu) {}

    fn close(&mut self) {
        if let Some(player) = self.player.take() {
            player.stop();
        }
        self.device_sink = None;
    }
}

fn pcm_i16_le_to_f32(data: &[u8]) -> Vec<f32> {
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            f32::from(sample) / f32::from(i16::MAX)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_samples_are_normalised() {
        let data = [0x00, 0x00, 0xff, 0x7f, 0x01, 0x80];
        let samples = pcm_i16_le_to_f32(&data);
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0], 0.0);
        assert!((samples[1] - 1.0).abs() < 1e-6);
        assert!(samples[2] < -0.99);
        assert!(pcm_i16_le_to_f32(&[1]).is_empty());
    }

    #[test]
    fn the_client_only_offers_pcm() {
        let handler = PcmAudioHandler::new();
        let formats = handler.get_formats();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].format, WaveFormat::PCM);
        assert_eq!(formats[0].n_samples_per_sec, 44_100);
    }

    #[test]
    fn volume_update_and_close_reset_state_safely() {
        let mut handler = PcmAudioHandler::new();
        handler.set_volume(VolumePdu {
            volume_left: u16::MAX / 2,
            volume_right: u16::MAX / 2,
        });
        assert!((handler.volume - 0.5).abs() < 0.01);
        handler.close();
        assert!(handler.player.is_none());
        assert!(handler.device_sink.is_none());
    }
}
