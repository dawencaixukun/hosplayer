//! 常驻 WASAPI 低延迟播放引擎（cpal）：CABLE Input 虚拟声卡流 + 扬声器本地试听流（排除 CABLE）。
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayStats {
    pub pack: String,
    pub dur: f64,
    pub trigger_to_first_frame_ms: f64,
    pub estimated_audible_onset_ms: f64,
    pub total_play_ms: f64,
    pub underflows: u64,
}

struct ActiveSlot {
    pack_name: String,
    dur: f64,
    samples: Vec<f32>, // interleaved stereo @ stream rate
    pos: usize,        // frame index
    trigger: Instant,
    first_frame: Option<Instant>,
    pre_roll_ms: f64,
    paused_at: Option<Instant>,
}

fn find_device(cable_only: bool) -> Option<Device> {
    let host = cpal::default_host();
    if !cable_only {
        // 优先严格跟随 Windows 当前默认播放设备（任务栏选什么就从什么出声）
        if let Some(def) = host.default_output_device() {
            if let Ok(name) = def.name() {
                let low = name.to_lowercase();
                if !low.contains("cable input") && !low.contains("vb-audio") {
                    return Some(def);
                }
            }
        }
    }
    let devices = host.output_devices().ok()?;
    let mut fallback: Option<Device> = None;
    for dev in devices {
        let Ok(name) = dev.name() else { continue };
        let low = name.to_lowercase();
        let is_cable = low.contains("cable input") || low.contains("vb-audio");
        if cable_only {
            if low.contains("cable input") {
                return Some(dev);
            }
        } else if !is_cable {
            if low.contains("扬声器")
                || low.contains("speaker")
                || low.contains("headphone")
                || low.contains("耳机")
                || low.contains("realtek")
            {
                return Some(dev);
            }
            if fallback.is_none() {
                fallback = Some(dev);
            }
        }
    }
    if cable_only {
        None
    } else {
        fallback
    }
}

pub fn current_default_speaker_name() -> Option<String> {
    let host = cpal::default_host();
    let def = host.default_output_device()?;
    let name = def.name().ok()?;
    let low = name.to_lowercase();
    if low.contains("cable input") || low.contains("vb-audio") {
        None
    } else {
        Some(name)
    }
}

fn pick_config(dev: &Device, target_sr: u32) -> anyhow::Result<(StreamConfig, SampleFormat)> {
    let def = dev.default_output_config()?;
    let ch = def.channels().max(1);
    let sf = def.sample_format();
    let mut cfg: StreamConfig = def.into();
    cfg.sample_rate = cpal::SampleRate(target_sr);
    cfg.channels = ch;
    // Fallback to device default rate if target_sr unsupported
    if dev
        .supported_output_configs()
        .map(|mut it| {
            it.any(|r| {
                r.channels() == ch
                    && r.min_sample_rate().0 <= target_sr
                    && target_sr <= r.max_sample_rate().0
            })
        })
        .unwrap_or(false)
    {
        Ok((cfg, sf))
    } else {
        let def2 = dev.default_output_config()?;
        let sf2 = def2.sample_format();
        Ok((def2.into(), sf2))
    }
}

pub struct AudioEngine {
    stream: Option<Stream>,
    slot: Arc<Mutex<Option<ActiveSlot>>>,
    playing: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pub device_name: String,
    pub samplerate: u32,
    pub pre_roll_ms: f64,
    pub post_roll_ms: f64,
    pub last_error: Option<String>,
}

// SAFETY: Stream lives on the engine struct behind a Mutex and is only stopped/dropped once.
unsafe impl Send for AudioEngine {}

impl AudioEngine {
    pub fn open_cable(
        target_sr: u32,
        pre_roll_ms: f64,
        post_roll_ms: f64,
        on_finished: Arc<dyn Fn(PlayStats) + Send + Sync>,
    ) -> anyhow::Result<Self> {
        let dev = find_device(true)
            .ok_or_else(|| anyhow::anyhow!("找不到 CABLE Input 播放设备（VB-Cable 未安装或被禁用）"))?;
        Self::open_on_device(dev, target_sr, pre_roll_ms, post_roll_ms, Some(on_finished))
    }

    pub fn open_speaker_preview(
        target_sr: u32,
        on_finished: Arc<dyn Fn(PlayStats) + Send + Sync>,
    ) -> anyhow::Result<Self> {
        let dev = find_device(false)
            .ok_or_else(|| anyhow::anyhow!("找不到可用的扬声器输出设备"))?;
        Self::open_on_device(dev, target_sr, 0.0, 0.0, Some(on_finished))
    }

    fn open_on_device(
        dev: Device,
        target_sr: u32,
        pre_roll_ms: f64,
        post_roll_ms: f64,
        on_finished: Option<Arc<dyn Fn(PlayStats) + Send + Sync>>,
    ) -> anyhow::Result<Self> {
        let dev_name = dev.name().unwrap_or_default();
        let (cfg, sf) = pick_config(&dev, target_sr)?;
        let out_ch = cfg.channels as usize;
        let actual_sr = cfg.sample_rate.0;
        let slot: Arc<Mutex<Option<ActiveSlot>>> = Arc::new(Mutex::new(None));
        let playing = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let underflows = Arc::new(AtomicU64::new(0));

        let slot_cb = slot.clone();
        let play_cb = playing.clone();
        let paused_cb = paused.clone();
        let uf_err = underflows.clone();
        let err_fn = move |err: cpal::StreamError| {
            let s = err.to_string().to_lowercase();
            if s.contains("underflow") || s.contains("buffer") {
                uf_err.fetch_add(1, Ordering::Relaxed);
            }
        };
        let uf_cb = underflows.clone();

        macro_rules! build_stream {
            ($T:ty, $conv:expr) => {
                dev.build_output_stream(
                    &cfg,
                    move |data: &mut [$T], _| {
                        let now = Instant::now();
                        let mut done_stats: Option<PlayStats> = None;
                        {
                            let mut guard = slot_cb.lock();
                            let frames = data.len() / out_ch;
                            if let Some(active) = guard.as_mut() {
                                if paused_cb.load(Ordering::Relaxed) {
                                    for s in data.iter_mut() {
                                        *s = ($conv)(0.0);
                                    }
                                } else {
                                if active.first_frame.is_none() {
                                    active.first_frame = Some(now);
                                }
                                let total_frames = active.samples.len() / 2;
                                for f in 0..frames {
                                    if active.pos < total_frames {
                                        let l = active.samples[active.pos * 2];
                                        let r = active.samples[active.pos * 2 + 1];
                                        for c in 0..out_ch {
                                            let v = if c == 0 {
                                                l
                                            } else if c == 1 {
                                                r
                                            } else {
                                                0.5 * (l + r)
                                            };
                                            data[f * out_ch + c] = ($conv)(v);
                                        }
                                        active.pos += 1;
                                    } else {
                                        for c in 0..out_ch {
                                            data[f * out_ch + c] = ($conv)(0.0);
                                        }
                                    }
                                }
                                if active.pos >= total_frames {
                                    let first = active.first_frame.unwrap_or(now);
                                    let first_ms = first.duration_since(active.trigger).as_secs_f64() * 1000.0;
                                    let total_ms = now.duration_since(active.trigger).as_secs_f64() * 1000.0;
                                    done_stats = Some(PlayStats {
                                        pack: active.pack_name.clone(),
                                        dur: active.dur,
                                        trigger_to_first_frame_ms: (first_ms * 10.0).round() / 10.0,
                                        estimated_audible_onset_ms: ((first_ms + active.pre_roll_ms) * 10.0).round() / 10.0,
                                        total_play_ms: (total_ms * 10.0).round() / 10.0,
                                        underflows: uf_cb.load(Ordering::Relaxed),
                                    });
                                    *guard = None;
                                    play_cb.store(false, Ordering::Relaxed);
                                }
                                }
                            } else {
                                for s in data.iter_mut() {
                                    *s = ($conv)(0.0);
                                }
                            }
                        }
                        if let (Some(st), Some(cb)) = (done_stats, &on_finished) {
                            cb(st);
                        }
                    },
                    err_fn,
                    None,
                )?
            };
        }

        let stream = match sf {
            SampleFormat::F32 => build_stream!(f32, |v: f32| v.clamp(-1.0, 1.0)),
            SampleFormat::I16 => build_stream!(i16, |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16),
            SampleFormat::U16 => {
                build_stream!(u16, |v: f32| ((v.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16)
            }
            other => anyhow::bail!("不支持的采样格式：{other:?}"),
        };
        stream.play()?;
        Ok(Self {
            stream: Some(stream),
            slot,
            playing,
            paused,
            device_name: dev_name,
            samplerate: actual_sr,
            pre_roll_ms,
            post_roll_ms,
            last_error: None,
        })
    }

    pub fn play(&self, pack_name: String, dur: f64, stereo_samples: &[f32]) -> anyhow::Result<()> {
        if self.stream.is_none() {
            anyhow::bail!("播放流未打开");
        }
        let trigger = Instant::now();
        let pre_frames = (self.samplerate as f64 * self.pre_roll_ms / 1000.0).round() as usize;
        let post_frames = (self.samplerate as f64 * self.post_roll_ms / 1000.0).round() as usize;
        let mut buf = Vec::with_capacity((pre_frames + post_frames) * 2 + stereo_samples.len());
        buf.resize(pre_frames * 2, 0.0);
        buf.extend_from_slice(stereo_samples);
        buf.resize(buf.len() + post_frames * 2, 0.0);
        *self.slot.lock() = Some(ActiveSlot {
            pack_name,
            dur,
            samples: buf,
            pos: 0,
            trigger,
            first_frame: None,
            pre_roll_ms: self.pre_roll_ms,
            paused_at: None,
        });
        self.paused.store(false, Ordering::Relaxed);
        self.playing.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn stop(&self) {
        *self.slot.lock() = None;
        self.paused.store(false, Ordering::Relaxed);
        self.playing.store(false, Ordering::Relaxed);
    }

    /// 暂停/恢复：暂停时输出静音且不推进播放位置；恢复时把暂停时长从计时里抹掉。
    pub fn set_paused(&self, paused: bool) {
        let was = self.paused.swap(paused, Ordering::Relaxed);
        if was == paused {
            return;
        }
        let mut guard = self.slot.lock();
        if let Some(active) = guard.as_mut() {
            if paused {
                active.paused_at = Some(Instant::now());
            } else if let Some(t) = active.paused_at.take() {
                let d = t.elapsed();
                active.trigger += d;
                if let Some(ff) = active.first_frame {
                    active.first_frame = Some(ff + d);
                }
            }
        }
    }

    /// 实时跳转到播放缓冲的指定比例位置（0.0..=1.0），零杂音无缝续播。
    pub fn seek(&self, ratio: f64) -> bool {
        let mut guard = self.slot.lock();
        if let Some(active) = guard.as_mut() {
            let total_frames = active.samples.len() / 2;
            if total_frames == 0 {
                return false;
            }
            let r = ratio.clamp(0.0, 0.995);
            let target = ((total_frames as f64) * r).round() as usize;
            active.pos = target.min(total_frames.saturating_sub(1));
            return true;
        }
        false
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn is_open(&self) -> bool {
        self.stream.is_some()
    }
}

/// 生成一段极其柔和的完成提示音（仅经扬声器播放，绝不进入 CABLE 虚拟麦）。
pub fn make_done_chime_stereo(samplerate: u32) -> Vec<f32> {
    let dur_s = 0.14_f64;
    let frames = (samplerate as f64 * dur_s).round() as usize;
    let mut out = Vec::with_capacity(frames * 2);
    let f1 = 880.0_f64;
    let f2 = 1318.5_f64; // E6 轻柔双音泛音
    for i in 0..frames {
        let t = i as f64 / samplerate as f64;
        let attack = (t / 0.008).min(1.0);
        let decay = (-t * 22.0).exp();
        let env = attack * decay * 0.16;
        let sig = ((2.0 * std::f64::consts::PI * f1 * t).sin() * 0.72
            + (2.0 * std::f64::consts::PI * f2 * t).sin() * 0.28)
            * env;
        let v = sig as f32;
        out.push(v);
        out.push(v);
    }
    out
}
