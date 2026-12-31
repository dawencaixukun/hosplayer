//! 语音包加载、微信适配（零相位 FFT 带限 + 只降不升 RMS 归一化 + 峰值封顶）、波形峰值、导入与裁剪。
use chrono::Local;
use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const ACTIVE_FRAME_MS: f64 = 20.0;
const ACTIVE_GATE_DB: f64 = 30.0;
const ADAPT_TAG: &str = "_微信适配";
const MANIFEST_NAME: &str = "manifest.json";

#[derive(Debug, Clone)]
pub struct Pack {
    pub path: PathBuf,
    pub source_path: PathBuf,
    pub name: String,
    /// 相对 packs 根目录的所在目录（正斜杠，如 "抖音/搞笑"；根目录为空串）。
    pub rel_dir: String,
    pub samples: Vec<f32>, // interleaved stereo (L, R, L, R...)
    pub samplerate: u32,
    pub duration_s: f64,
    pub source_rate: u32,
    pub source_channels: u16,
    pub peak_dbfs: f64,
    pub rms_dbfs: Option<f64>,
    pub orig_rms_dbfs: Option<f64>,
    pub gain_db: f64,
    pub short: bool,
    pub adapted: bool,
    pub no_voice: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackDto {
    pub index: usize,
    pub name: String,
    pub dir: String,
    pub source_file: String,
    pub duration_s: f64,
    pub source_rate: u32,
    pub samplerate: u32,
    pub peak_dbfs: f64,
    pub rms_dbfs: Option<f64>,
    pub orig_rms_dbfs: Option<f64>,
    pub gain_db: f64,
    pub short: bool,
    pub adapted: bool,
    pub no_voice: bool,
}

impl Pack {
    pub fn to_dto(&self, index: usize) -> PackDto {
        PackDto {
            index,
            name: self.name.clone(),
            dir: self.rel_dir.clone(),
            source_file: self
                .source_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            duration_s: (self.duration_s * 100.0).round() / 100.0,
            source_rate: self.source_rate,
            samplerate: self.samplerate,
            peak_dbfs: (self.peak_dbfs * 10.0).round() / 10.0,
            rms_dbfs: self.rms_dbfs.map(|v| (v * 10.0).round() / 10.0),
            orig_rms_dbfs: self.orig_rms_dbfs.map(|v| (v * 10.0).round() / 10.0),
            gain_db: (self.gain_db * 100.0).round() / 100.0,
            short: self.short,
            adapted: self.adapted,
            no_voice: self.no_voice,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct AdaptParams {
    target_sr: u32,
    target_rms_dbfs: f64,
    peak_ceiling_dbfs: f64,
    lowpass_hz: f64,
    highpass_hz: f64,
    transition_hz: f64,
    #[serde(default)]
    dsp_version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManifestEntry {
    src_sha1: String,
    params: AdaptParams,
    src_file: String,
    adapted_file: String,
    orig_rms_dbfs: Option<f64>,
    adapted_rms_dbfs: Option<f64>,
    peak_dbfs: f64,
    gain_db: f64,
    duration_s: f64,
    source_rate: u32,
    source_channels: u16,
    source_subtype: String,
    no_voice: bool,
}

pub fn db(v: f64) -> f64 {
    20.0 * v.max(1e-12).log10()
}

pub fn active_rms_dbfs(mono: &[f32], sr: u32) -> Option<f64> {
    if mono.is_empty() {
        return None;
    }
    let frame = ((sr as f64 * ACTIVE_FRAME_MS / 1000.0).round() as usize).max(1);
    let nf = mono.len() / frame;
    let frame_rms: Vec<f64> = if nf >= 1 {
        (0..nf)
            .map(|i| {
                let slice = &mono[i * frame..(i + 1) * frame];
                let sum_sq: f64 = slice.iter().map(|&s| (s as f64) * (s as f64)).sum();
                (sum_sq / frame as f64).sqrt()
            })
            .collect()
    } else {
        let sum_sq: f64 = mono.iter().map(|&s| (s as f64) * (s as f64)).sum();
        vec![(sum_sq / mono.len() as f64).sqrt()]
    };
    let pmax = frame_rms.iter().copied().fold(0.0_f64, f64::max);
    if pmax < 1e-7 {
        return None;
    }
    let thr = pmax * 10.0_f64.powf(-ACTIVE_GATE_DB / 20.0);
    let sel: Vec<f64> = frame_rms.into_iter().filter(|&r| r > thr).collect();
    if sel.is_empty() {
        return None;
    }
    let mean_sq = sel.iter().map(|r| r * r).sum::<f64>() / sel.len() as f64;
    Some(db(mean_sq.sqrt()))
}

fn stereo_to_mono(stereo: &[f32]) -> Vec<f32> {
    stereo
        .chunks_exact(2)
        .map(|ch| 0.5 * (ch[0] + ch[1]))
        .collect()
}

fn peak_abs(samples: &[f32]) -> f32 {
    samples
        .iter()
        .map(|s| s.abs())
        .fold(0.0_f32, f32::max)
}

fn sha1_hex(path: &Path) -> anyhow::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 通用音频解码：优先 hound 读 WAV，失败则用 symphonia 解码（支持 MP3/float WAV/24-bit WAV）。
pub fn decode_audio_stereo(path: &Path) -> anyhow::Result<(Vec<f32>, u32, u16)> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if ext == "wav" {
        if let Ok(mut reader) = hound::WavReader::open(path) {
            let spec = reader.spec();
            let ch = spec.channels.max(1) as usize;
            let raw: Vec<f32> = match spec.sample_format {
                hound::SampleFormat::Float => reader
                    .samples::<f32>()
                    .filter_map(|s| s.ok())
                    .collect(),
                hound::SampleFormat::Int => {
                    let scale = match spec.bits_per_sample {
                        8 => 128.0_f32,
                        16 => 32768.0_f32,
                        24 => 8388608.0_f32,
                        32 => 2147483648.0_f32,
                        _ => (1u64 << (spec.bits_per_sample.saturating_sub(1))) as f32,
                    };
                    reader
                        .samples::<i32>()
                        .filter_map(|s| s.ok())
                        .map(|v| {
                            if spec.bits_per_sample == 8 {
                                (v as f32 - 128.0) / 128.0
                            } else {
                                v as f32 / scale
                            }
                        })
                        .collect()
                }
            };
            if !raw.is_empty() {
                let frames = raw.len() / ch;
                let mut stereo = Vec::with_capacity(frames * 2);
                for f in 0..frames {
                    let l = raw[f * ch];
                    let r = if ch >= 2 { raw[f * ch + 1] } else { l };
                    stereo.push(l);
                    stereo.push(r);
                }
                return Ok((stereo, spec.sample_rate, spec.channels));
            }
        }
    }

    // Symphonia fallback (MP3, unusual WAV)
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if !ext.is_empty() {
        hint.with_extension(&ext);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| anyhow::anyhow!("找不到可用音轨"))?;
    let track_id = track.id;
    let sr = track.codec_params.sample_rate.unwrap_or(48000);
    let src_ch = track
        .codec_params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(1);

    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut stereo: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let Ok(decoded) = decoder.decode(&packet) else {
            continue;
        };
        let spec = *decoded.spec();
        let ch = spec.channels.count().max(1);
        if sample_buf.is_none() || sample_buf.as_ref().unwrap().capacity() < decoded.capacity() {
            sample_buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        }
        let buf = sample_buf.as_mut().unwrap();
        buf.copy_interleaved_ref(decoded);
        let data = buf.samples();
        let frames = data.len() / ch;
        for f in 0..frames {
            let l = data[f * ch];
            let r = if ch >= 2 { data[f * ch + 1] } else { l };
            stereo.push(l);
            stereo.push(r);
        }
    }

    if stereo.is_empty() {
        anyhow::bail!("音频内容为空");
    }
    Ok((stereo, sr, src_ch))
}

/// 线性+Sinc 轻量重采样或 FFT 重采样（对 48k 目标速率用 FFT，与 Python 版一致）。
fn resample_channel(ch: &[f32], sr_in: u32, sr_out: u32) -> Vec<f32> {
    if sr_in == sr_out || ch.is_empty() {
        return ch.to_vec();
    }
    let n_in = ch.len();
    let n_out = ((n_in as f64) * (sr_out as f64) / (sr_in as f64)).round() as usize;
    if n_out == 0 {
        return Vec::new();
    }
    let mut planner = FftPlanner::<f64>::new();
    let fft_fwd = planner.plan_fft_forward(n_in);
    let fft_inv = planner.plan_fft_inverse(n_out);

    let mut inp: Vec<Complex<f64>> = ch.iter().map(|&v| Complex::new(v as f64, 0.0)).collect();
    fft_fwd.process(&mut inp);

    let mut out = vec![Complex::new(0.0, 0.0); n_out];
    let half_in = n_in / 2;
    let half_out = n_out / 2;
    let m = half_in.min(half_out);
    // positive freqs
    for k in 0..=m {
        if k < n_out && k < n_in {
            out[k] = inp[k];
        }
    }
    // negative freqs
    for k in 1..m {
        if n_in >= k && n_out >= k {
            out[n_out - k] = inp[n_in - k];
        }
    }
    fft_inv.process(&mut out);
    let scale = 1.0 / (n_in as f64);
    out.into_iter().map(|c| (c.re * scale) as f32).collect()
}

/// 自适应音色参数：根据原包 120-250Hz 暖度与 1k-4kHz 尖锐度之比自动决定塑形曲线，
/// 避免给本身偏薄/像外放手机录制的声音（如《天黑黑》《小幸运》）再叠高频刺耳感。
#[derive(Debug, Clone, Copy)]
struct ToneProfile {
    hp_hz: f64,
    lp_hz: f64,
    low_db: f64,
    pres_db: f64,
}

fn detect_tone_profile(mono: &[f32], sr: u32, base_hp: f64, base_lp: f64) -> ToneProfile {
    let n = mono.len().min((sr as usize).saturating_mul(30));
    if n < 256 {
        return ToneProfile {
            hp_hz: base_hp,
            lp_hz: base_lp,
            low_db: 0.0,
            pres_db: 0.0,
        };
    }
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let denom = (n.saturating_sub(1)).max(1) as f64;
    let mut buf: Vec<Complex<f64>> = mono[..n]
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let w = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / denom).cos());
            Complex::new(s as f64 * w, 0.0)
        })
        .collect();
    fwd.process(&mut buf);

    let mut warm = 0.0_f64;
    let mut tinny = 0.0_f64;
    for k in 0..=(n / 2) {
        let fr = (k as f64) * (sr as f64) / (n as f64);
        if (120.0..250.0).contains(&fr) {
            warm += buf[k].norm_sqr();
        } else if (1000.0..4000.0).contains(&fr) {
            tinny += buf[k].norm_sqr();
        }
    }
    let wb_db = 10.0 * (warm.max(1e-18) / tinny.max(1e-18)).log10();

    if wb_db < -4.0 {
        // 偏薄 / 外放手机感（如《天黑黑》《小幸运》）：补 250Hz 暖度、削 2kHz 刺耳感、柔和收高频
        let t = ((-4.0 - wb_db) / 12.0).clamp(0.0, 1.0);
        ToneProfile {
            hp_hz: 95.0,
            lp_hz: (6200.0 - 600.0 * t).min(base_lp.max(5600.0)),
            low_db: 2.0 + 2.5 * t,
            pres_db: -1.5 - 2.0 * t,
        }
    } else if wb_db > 3.0 {
        // 偏暖干声（如《有缘无分》《梦醒时分》）：保留厚度，仅极轻提清晰度
        ToneProfile {
            hp_hz: base_hp,
            lp_hz: base_lp,
            low_db: -1.2,
            pres_db: 1.0,
        }
    } else {
        // 均衡曲目：保持自然不染色
        ToneProfile {
            hp_hz: 110.0,
            lp_hz: base_lp.min(7200.0),
            low_db: 0.0,
            pres_db: 0.0,
        }
    }
}

/// 零相位 FFT 微信语音/伴奏塑形：高通去轰头低音 + 低通柔化刺耳高频 + 自适应音色平衡 EQ。
fn bandlimit_channel(ch: &[f32], sr: u32, prof: ToneProfile, transition_hz: f64) -> Vec<f32> {
    if ch.is_empty() || (prof.hp_hz <= 0.0 && prof.lp_hz <= 0.0) {
        return ch.to_vec();
    }
    let n = ch.len();
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let mut buf: Vec<Complex<f64>> = ch.iter().map(|&v| Complex::new(v as f64, 0.0)).collect();
    fwd.process(&mut buf);

    let nyq = sr as f64 / 2.0;
    let hp_trans = 70.0_f64;
    let lp_trans = transition_hz.max(50.0);
    let hp_lo = (prof.hp_hz - hp_trans / 2.0).max(0.0);
    let hp_hi = (prof.hp_hz + hp_trans / 2.0).min(nyq);
    let lp_lo = (prof.lp_hz - lp_trans / 2.0).max(0.0);
    let lp_hi = (prof.lp_hz + lp_trans / 2.0).min(nyq);
    let log_low = 250.0_f64.log2();
    let log_pres = 2000.0_f64.log2();

    for (k, val) in buf.iter_mut().enumerate() {
        let bin = if k <= n / 2 { k } else { n - k };
        let fr = (bin as f64) * (sr as f64) / (n as f64);
        let mut g = 1.0_f64;
        if prof.hp_hz > 0.0 && prof.hp_hz < nyq {
            if fr <= hp_lo {
                g = 0.0;
            } else if fr < hp_hi {
                g *= 0.5 * (1.0 - (std::f64::consts::PI * (fr - hp_lo) / (hp_hi - hp_lo).max(1e-9)).cos());
            }
        }
        if prof.lp_hz > 0.0 && prof.lp_hz < nyq {
            if fr >= lp_hi {
                g = 0.0;
            } else if fr > lp_lo {
                g *= 0.5 * (1.0 + (std::f64::consts::PI * (fr - lp_lo) / (lp_hi - lp_lo).max(1e-9)).cos());
            }
        }
        if g > 1e-6 && fr > 1.0 && (prof.low_db.abs() > 0.01 || prof.pres_db.abs() > 0.01) {
            let logf = fr.log2();
            let d_low = (logf - log_low) / 0.65;
            let d_pres = (logf - log_pres) / 0.85;
            let eq_db = prof.low_db * (-0.5 * d_low * d_low).exp()
                + prof.pres_db * (-0.5 * d_pres * d_pres).exp();
            g *= 10.0_f64.powf(eq_db / 20.0);
        }
        *val *= g;
    }

    inv.process(&mut buf);
    let norm = 1.0 / (n as f64);
    buf.into_iter().map(|c| (c.re * norm) as f32).collect()
}

/// 轻压宽立体声伴奏（Mid/Side 处理）：居中人声几乎不变，左右宽铺乐器/混响压低约 5.2 dB。
fn focus_vocal_mid_side(l: &[f32], r: &[f32], side_gain: f32) -> Vec<f32> {
    let n = l.len().min(r.len());
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        let mid = 0.5 * (l[i] + r[i]);
        let side = 0.5 * (l[i] - r[i]) * side_gain;
        out.push(mid + side);
        out.push(mid - side);
    }
    out
}

fn split_stereo(stereo: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let n = stereo.len() / 2;
    let mut l = Vec::with_capacity(n);
    let mut r = Vec::with_capacity(n);
    for ch in stereo.chunks_exact(2) {
        l.push(ch[0]);
        r.push(ch[1]);
    }
    (l, r)
}

fn join_stereo(l: &[f32], r: &[f32]) -> Vec<f32> {
    let n = l.len().min(r.len());
    let mut out = Vec::with_capacity(n * 2);
    for i in 0..n {
        out.push(l[i]);
        out.push(r[i]);
    }
    out
}

fn write_wav_pcm16(path: &Path, stereo: &[f32], sr: u32) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&tmp, spec)?;
    for &s in stereo {
        let clamped = s.clamp(-1.0, 1.0);
        writer.write_sample((clamped * 32767.0).round() as i16)?;
    }
    writer.finalize()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn read_wav_resampled(path: &Path, target_sr: u32) -> anyhow::Result<(Vec<f32>, u32, u16, Option<f64>)> {
    let (stereo, sr, src_ch) = decode_audio_stereo(path)?;
    let out = if sr != target_sr {
        let (l, r) = split_stereo(&stereo);
        let rl = resample_channel(&l, sr, target_sr);
        let rr = resample_channel(&r, sr, target_sr);
        join_stereo(&rl, &rr)
    } else {
        stereo
    };
    let rms = active_rms_dbfs(&stereo_to_mono(&out), target_sr);
    Ok((out, sr, src_ch, rms))
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    while ia.peek().is_some() || ib.peek().is_some() {
        match (ia.peek().copied(), ib.peek().copied()) {
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut sa = String::new();
                while ia.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                    sa.push(ia.next().unwrap());
                }
                let mut sb = String::new();
                while ib.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                    sb.push(ib.next().unwrap());
                }
                let na: u64 = sa.parse().unwrap_or(0);
                let nb: u64 = sb.parse().unwrap_or(0);
                if na != nb {
                    return na.cmp(&nb);
                }
            }
            (Some(ca), Some(cb)) => {
                let la = ca.to_lowercase().to_string();
                let lb = cb.to_lowercase().to_string();
                if la != lb {
                    return la.cmp(&lb);
                }
                ia.next();
                ib.next();
            }
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => break,
        }
    }
    std::cmp::Ordering::Equal
}

fn adapt_params(
    target_sr: u32,
    target_rms_dbfs: f64,
    peak_ceiling_dbfs: f64,
    lowpass_hz: f64,
    highpass_hz: f64,
    transition_hz: f64,
) -> AdaptParams {
    AdaptParams {
        target_sr,
        target_rms_dbfs: (target_rms_dbfs * 100.0).round() / 100.0,
        peak_ceiling_dbfs: (peak_ceiling_dbfs * 100.0).round() / 100.0,
        lowpass_hz: (lowpass_hz * 10.0).round() / 10.0,
        highpass_hz: (highpass_hz * 10.0).round() / 10.0,
        transition_hz: (transition_hz * 10.0).round() / 10.0,
        dsp_version: 3,
    }
}

/// 适配参数指纹：每个档位一份独立缓存目录，切回算过的档位直接命中。
fn params_key(p: &AdaptParams) -> String {
    format!(
        "v{}_sr{}_rms{:.2}_peak{:.2}_lp{:.1}_hp{:.1}_tr{:.1}",
        p.dsp_version,
        p.target_sr,
        p.target_rms_dbfs,
        p.peak_ceiling_dbfs,
        p.lowpass_hz,
        p.highpass_hz,
        p.transition_hz
    )
}

const ADAPT_CACHE_DIRS: usize = 4;

/// 只保留最近用过的几个档位缓存目录（当前档位必留），其余淘汰，避免目录无限膨胀。
fn prune_adapt_caches(root: &Path, keep_key: &str) {
    let Ok(rd) = fs::read_dir(root) else { return };
    let mut dirs: Vec<(std::time::SystemTime, String)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() && name.starts_with("v") && name.contains("_rms") {
            let t = fs::metadata(p.join(MANIFEST_NAME))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            dirs.push((t, name));
        }
    }
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    let mut kept = 0usize;
    for (_, name) in dirs {
        if name == keep_key {
            kept += 1;
            continue;
        }
        if kept < ADAPT_CACHE_DIRS {
            kept += 1;
        } else {
            let _ = fs::remove_dir_all(root.join(&name));
        }
    }
}

/// 删除某个语音包在所有档位缓存目录里的适配文件 + manifest 记录（重命名/删除时用）。
/// rel_dir 为该包相对 packs 根目录的目录（正斜杠，根目录为空串）。
pub fn purge_adapted(adapt_root: &Path, rel_dir: &str, stem: &str) {
    let file_name = format!("{stem}{ADAPT_TAG}.wav");
    let man_key = if rel_dir.is_empty() { file_name.clone() } else { format!("{rel_dir}/{file_name}") };
    let mut targets: Vec<PathBuf> = vec![adapt_root.to_path_buf()];
    if let Ok(rd) = fs::read_dir(adapt_root) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                targets.push(e.path());
            }
        }
    }
    for dir in targets {
        let f = if rel_dir.is_empty() { dir.join(&file_name) } else { dir.join(rel_dir).join(&file_name) };
        if f.is_file() {
            let _ = fs::remove_file(&f);
        }
        let man_path = dir.join(MANIFEST_NAME);
        if let Ok(txt) = fs::read_to_string(&man_path) {
            if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&txt) {
                if let Some(map) = val.as_object_mut() {
                    if map.remove(&man_key).is_some() {
                        if let Ok(out) = serde_json::to_string_pretty(&val) {
                            let _ = fs::write(&man_path, out);
                        }
                    }
                }
            }
        }
    }
}

/// 递归收集 packs 目录下的 wav（最多 6 层），返回 (相对目录, 路径)，按目录+文件名自然序。
fn collect_wav_files(root: &Path) -> (Vec<(String, PathBuf)>, Vec<String>) {
    fn walk(dir: &Path, rel: &str, depth: usize, out: &mut Vec<(String, PathBuf)>, errs: &mut Vec<String>) {
        if depth > 6 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            // 只记相对路径（根目录为空串），文案由前端统一拼
            errs.push(rel.to_string());
            return;
        };
        let mut dirs: Vec<(String, PathBuf)> = Vec::new();
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                dirs.push((name, p));
            } else if p.is_file()
                && p.extension()
                    .map(|x| x.to_string_lossy().eq_ignore_ascii_case("wav"))
                    .unwrap_or(false)
            {
                files.push((name, p));
            }
        }
        files.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        for (n, p) in files {
            let _ = n;
            out.push((rel.to_string(), p));
        }
        dirs.sort_by(|a, b| natural_cmp(&a.0, &b.0));
        for (n, p) in dirs {
            let child_rel = if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") };
            walk(&p, &child_rel, depth + 1, out, errs);
        }
    }
    let mut out = Vec::new();
    let mut errs = Vec::new();
    if root.is_dir() {
        walk(root, "", 0, &mut out, &mut errs);
    }
    (out, errs)
}

/// 侧栏目录项：packs 下的真实子文件夹 + 里面的语音包数量（递归统计）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntryDto {
    pub name: String,
    pub path: String,
    pub count: usize,
}

fn count_wavs(dir: &Path, depth: usize) -> usize {
    if depth > 6 {
        return 0;
    }
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut n = 0usize;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            n += count_wavs(&p, depth + 1);
        } else if p
            .extension()
            .map(|x| x.to_string_lossy().eq_ignore_ascii_case("wav"))
            .unwrap_or(false)
        {
            n += 1;
        }
    }
    n
}

/// 当前目录不存在时回退到最近一个仍存在的上级（最差回根）。返回 (新目录, 是否发生了回退)。
pub fn fallback_existing_dir(packs_root: &Path, cur: &str) -> (String, bool) {
    if cur.is_empty() {
        return (String::new(), false);
    }
    let mut c = cur.to_string();
    let mut fell = false;
    while !c.is_empty() && !packs_root.join(&c).is_dir() {
        c = c.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default();
        fell = true;
    }
    (c, fell)
}

/// 递归统计：(语音包数, 子文件夹数)。删除确认用—必须是全深度总量，不是同层计数。
pub fn count_recursive(dir: &Path) -> (usize, usize) {
    fn walk(p: &Path, packs: &mut usize, subdirs: &mut usize) {
        let Ok(rd) = fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                *subdirs += 1;
                walk(&path, packs, subdirs);
            } else if path
                .extension()
                .map(|x| x.to_string_lossy().eq_ignore_ascii_case("wav"))
                .unwrap_or(false)
            {
                *packs += 1;
            }
        }
    }
    let (mut packs, mut subdirs) = (0usize, 0usize);
    walk(dir, &mut packs, &mut subdirs);
    (packs, subdirs)
}

/// 列出 rel 目录下的直接子文件夹（自然序）。
pub fn list_dirs(packs_root: &Path, rel: &str) -> Vec<DirEntryDto> {
    let base = if rel.is_empty() { packs_root.to_path_buf() } else { packs_root.join(rel) };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&base) else { return out };
    let mut names: Vec<(String, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() && !name.starts_with('.') {
            names.push((name, p));
        }
    }
    names.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    for (name, p) in names {
        let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        out.push(DirEntryDto { name, path, count: count_wavs(&p, 0) });
    }
    out
}

fn load_manifest(adapt_dir: &Path) -> BTreeMap<String, ManifestEntry> {
    fs::read_to_string(adapt_dir.join(MANIFEST_NAME))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_manifest(adapt_dir: &Path, man: &BTreeMap<String, ManifestEntry>) {
    let tmp = adapt_dir.join("manifest.json.tmp");
    if let Ok(json) = serde_json::to_string_pretty(man) {
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, adapt_dir.join(MANIFEST_NAME));
        }
    }
}

/// 前瞻平滑包络限幅器（Stereo-linked Lookahead Envelope Limiter）：
/// 替代逐采样 tanh 削波，避免鼓点/低音与人声叠加产生奇次谐波破音和电流声。
fn lookahead_limit_stereo(y: &mut [f32], sr: u32, ceil: f32) {
    let frames = y.len() / 2;
    if frames == 0 {
        return;
    }
    let blk = (sr / 1000).max(1) as usize; // 1ms block
    let nb = (frames + blk - 1) / blk;
    let mut b_min = vec![1.0_f32; nb];
    for b in 0..nb {
        let a = b * blk;
        let end = (a + blk).min(frames);
        let mut pk = 0.0_f32;
        for f in a..end {
            let m = y[f * 2].abs().max(y[f * 2 + 1].abs());
            if m > pk {
                pk = m;
            }
        }
        if pk > ceil {
            b_min[b] = ceil / pk;
        }
    }

    // 5ms 前瞻最小值窗口
    let la_b = 5usize;
    let mut b_la = vec![1.0_f32; nb];
    for b in 0..nb {
        let end = (b + la_b + 1).min(nb);
        let mut mn = 1.0_f32;
        for j in b..end {
            if b_min[j] < mn {
                mn = b_min[j];
            }
        }
        b_la[b] = mn;
    }

    // 2.5ms 平滑攻击 + 110ms 平滑释放
    let att_c = (-1.0_f32 / 2.5_f32).exp();
    let rel_c = (-1.0_f32 / 110.0_f32).exp();
    let mut env_b = vec![1.0_f32; nb];
    let mut cur = 1.0_f32;
    for b in 0..nb {
        let tgt = b_la[b];
        let c = if tgt < cur { att_c } else { rel_c };
        cur = c * cur + (1.0 - c) * tgt;
        if cur > tgt {
            cur = tgt;
        }
        env_b[b] = cur;
    }

    // 线性插值回采样率并施加安全硬上限（极罕见 0.1ms 边缘兜底）
    for f in 0..frames {
        let pos = (f as f32 + 0.5) / blk as f32 - 0.5;
        let g = if pos <= 0.0 {
            env_b[0]
        } else if pos >= (nb - 1) as f32 {
            env_b[nb - 1]
        } else {
            let i0 = pos.floor() as usize;
            let frac = pos - i0 as f32;
            env_b[i0] + (env_b[i0 + 1] - env_b[i0]) * frac
        };
        let mut l = y[f * 2] * g;
        let mut r = y[f * 2 + 1] * g;
        let pk = l.abs().max(r.abs());
        if pk > ceil {
            let fix = ceil / pk;
            l *= fix;
            r *= fix;
        }
        y[f * 2] = l;
        y[f * 2 + 1] = r;
    }
}

/// 双向响度对齐 + 双遍前瞻平滑包络限幅，让伴奏歌干净饱满且留出微信 SILK 安全余量。
fn normalize_with_soft_limit(
    y: &mut [f32],
    sr: u32,
    target_rms_dbfs: f64,
    peak_ceiling_dbfs: f64,
) -> f64 {
    let peak0 = peak_abs(y) as f64;
    if peak0 <= 1e-6 {
        return 0.0;
    }
    let Some(lr) = active_rms_dbfs(&stereo_to_mono(y), sr) else {
        return 0.0;
    };
    let mut gain_db = (target_rms_dbfs - lr).clamp(-24.0, 26.0);
    let g = 10.0_f64.powf(gain_db / 20.0) as f32;
    for s in y.iter_mut() {
        *s *= g;
    }
    let ceil = 10.0_f64.powf(peak_ceiling_dbfs.clamp(-12.0, -0.3) / 20.0) as f32;
    lookahead_limit_stereo(y, sr, ceil);

    // 若限幅压低了超过 0.3 dB 响度，轻补最多 +3 dB 再走一遍平滑限幅
    if let Some(r1) = active_rms_dbfs(&stereo_to_mono(y), sr) {
        let deficit = target_rms_dbfs - r1;
        if deficit > 0.3 {
            let mk_db = deficit.min(3.0);
            let mg = 10.0_f64.powf(mk_db / 20.0) as f32;
            for s in y.iter_mut() {
                *s *= mg;
            }
            lookahead_limit_stereo(y, sr, ceil);
            gain_db += mk_db;
        }
    }
    gain_db
}

/// 目标档位是否整库命中缓存：只查 manifest + 文件时间（stat），不读音频，秒判。
/// 用于决定走「同步秒切、不闪正在应用」还是「后台重适配」。
pub fn adapt_cache_ready(
    packs_dir: &Path,
    adapt_root: &Path,
    target_sr: u32,
    target_rms_dbfs: f64,
    peak_ceiling_dbfs: f64,
    lowpass_hz: f64,
    highpass_hz: f64,
    transition_hz: f64,
) -> bool {
    let params = adapt_params(
        target_sr,
        target_rms_dbfs,
        peak_ceiling_dbfs,
        lowpass_hz,
        highpass_hz,
        transition_hz,
    );
    let dir = adapt_root.join(params_key(&params));
    let man = load_manifest(&dir);
    if !packs_dir.is_dir() {
        return false;
    }
    let (files, _errs) = collect_wav_files(packs_dir);
    for (rel_dir, p) in files {
        let stem = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let out_name = format!("{stem}{ADAPT_TAG}.wav");
        let key = if rel_dir.is_empty() { out_name.clone() } else { format!("{rel_dir}/{out_name}") };
        let out_path = if rel_dir.is_empty() { dir.join(&out_name) } else { dir.join(&rel_dir).join(&out_name) };
        let Ok(out_meta) = fs::metadata(&out_path) else { return false };
        let Some(entry) = man.get(&key) else { return false };
        if entry.params != params {
            return false;
        }
        // 源文件比适配文件新，说明源被改过 → 缓存不算命中
        if let (Ok(a), Ok(b)) = (out_meta.modified(), fs::metadata(&p).and_then(|m| m.modified())) {
            if a < b {
                return false;
            }
        }
    }
    true
}

pub fn load_library(
    packs_dir: &Path,
    adapt_dir: &Path,
    target_sr: u32,
    target_rms_dbfs: f64,
    peak_ceiling_dbfs: f64,
    min_seconds: f64,
    adapt: bool,
    native: bool,
    lowpass_hz: f64,
    highpass_hz: f64,
    transition_hz: f64,
) -> (Vec<Pack>, Vec<String>, Vec<String>) {
    let mut packs = Vec::new();
    let mut errs = Vec::new();
    if !packs_dir.is_dir() {
        errs.push(format!("语音包目录不存在：{}", packs_dir.display()));
        return (packs, errs, Vec::new());
    }
    // dir_errs：读不了的子目录相对路径（供侧栏提示 + 重试）；file_errs：单个包解码/写入问题
    let (files, dir_errs) = collect_wav_files(packs_dir);

    let params = adapt_params(
        target_sr,
        target_rms_dbfs,
        peak_ceiling_dbfs,
        lowpass_hz,
        highpass_hz,
        transition_hz,
    );
    let key = params_key(&params);
    let adapt_root = adapt_dir.to_path_buf();
    let adapt_dir: PathBuf = if adapt {
        let d = adapt_root.join(&key);
        let _ = fs::create_dir_all(&d);
        d
    } else {
        adapt_root.clone()
    };
    let mut man = if adapt {
        load_manifest(&adapt_dir)
    } else {
        BTreeMap::new()
    };
    let mut man_dirty = false;

    for (rel_dir, src) in files {
        let fname = if rel_dir.is_empty() {
            src.file_name().unwrap_or_default().to_string_lossy().to_string()
        } else {
            format!("{rel_dir}/{}", src.file_name().unwrap_or_default().to_string_lossy())
        };
        let stem = src
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        if adapt {
            let out_name = format!("{stem}{ADAPT_TAG}.wav");
            // 适配结果按源相对目录镜像存放，避免不同子目录里的同名包互相覆盖
            let out_key = if rel_dir.is_empty() { out_name.clone() } else { format!("{rel_dir}/{out_name}") };
            let out_dir = if rel_dir.is_empty() { adapt_dir.clone() } else { adapt_dir.join(&rel_dir) };
            let _ = fs::create_dir_all(&out_dir);
            let out_path = out_dir.join(&out_name);
            let Ok(sha1) = sha1_hex(&src) else {
                errs.push(format!("{fname}：计算哈希失败"));
                continue;
            };
            let entry_opt = man
                .get(&out_key)
                .filter(|e| out_path.is_file() && e.src_sha1 == sha1 && e.params == params)
                .cloned();

            let entry = if let Some(e) = entry_opt {
                e
            } else {
                match read_wav_resampled(&src, target_sr) {
                    Ok((data, src_sr, src_ch, orig_rms)) => {
                        let prof = detect_tone_profile(&stereo_to_mono(&data), target_sr, highpass_hz, lowpass_hz);
                        let (l, r) = split_stereo(&data);
                        let fl = bandlimit_channel(&l, target_sr, prof, transition_hz);
                        let fr = bandlimit_channel(&r, target_sr, prof, transition_hz);
                        // 轻压宽立体声伴奏（side * 0.55），让居中人声更突出清晰
                        let mut y = focus_vocal_mid_side(&fl, &fr, 0.55);
                        let gain_db = normalize_with_soft_limit(
                            &mut y,
                            target_sr,
                            target_rms_dbfs,
                            peak_ceiling_dbfs,
                        );
                        if let Err(e) = write_wav_pcm16(&out_path, &y, target_sr) {
                            errs.push(format!("{fname}：写入适配版失败 {e}"));
                            continue;
                        }
                        let (d2, _, _, rms2) = match read_wav_resampled(&out_path, target_sr) {
                            Ok(x) => x,
                            Err(e) => {
                                errs.push(format!("{fname}：回读适配版失败 {e}"));
                                continue;
                            }
                        };
                        let peak2 = peak_abs(&d2) as f64;
                        let new_entry = ManifestEntry {
                            src_sha1: sha1,
                            params: params.clone(),
                            src_file: fname.clone(),
                            adapted_file: out_key.clone(),
                            orig_rms_dbfs: orig_rms.map(|v| (v * 100.0).round() / 100.0),
                            adapted_rms_dbfs: rms2.map(|v| (v * 100.0).round() / 100.0),
                            peak_dbfs: (db(peak2.max(1e-12)) * 100.0).round() / 100.0,
                            gain_db: (gain_db * 100.0).round() / 100.0,
                            duration_s: ((d2.len() / 2) as f64 / target_sr as f64 * 10000.0).round() / 10000.0,
                            source_rate: src_sr,
                            source_channels: src_ch,
                            source_subtype: "PCM_16".into(),
                            no_voice: rms2.is_none(),
                        };
                        man.insert(out_key.clone(), new_entry.clone());
                        man_dirty = true;
                        new_entry
                    }
                    Err(e) => {
                        errs.push(format!("{fname}：{e}"));
                        continue;
                    }
                }
            };

            match read_wav_resampled(&out_path, target_sr) {
                Ok((data, _, _, rms)) => {
                    let peak = peak_abs(&data) as f64;
                    let dur = (data.len() / 2) as f64 / target_sr as f64;
                    packs.push(Pack {
                        path: out_path,
                        source_path: src,
                        name: stem,
                        rel_dir: rel_dir.clone(),
                        samples: data,
                        samplerate: target_sr,
                        duration_s: dur,
                        source_rate: entry.source_rate,
                        source_channels: entry.source_channels,
                        peak_dbfs: db(peak.max(1e-12)),
                        rms_dbfs: rms,
                        orig_rms_dbfs: entry.orig_rms_dbfs,
                        gain_db: entry.gain_db,
                        short: dur < min_seconds,
                        adapted: true,
                        no_voice: rms.is_none(),
                    });
                }
                Err(e) => errs.push(format!("{fname}：{e}")),
            }
        } else {
            match read_wav_resampled(&src, target_sr) {
                Ok((mut data, src_sr, src_ch, rms0)) => {
                    let dur = (data.len() / 2) as f64 / target_sr as f64;
                    // 原生直推档：不归一、不封顶、不滤波（仅重采样到 CABLE 采样率保证输出格式），
                    // 原包什么样进来就什么样出去；非原生关适配时仍保留防破音归一+限幅。
                    let gain_db = if native {
                        0.0
                    } else {
                        normalize_with_soft_limit(
                            &mut data,
                            target_sr,
                            target_rms_dbfs,
                            peak_ceiling_dbfs,
                        )
                    };
                    let rms_after = active_rms_dbfs(&stereo_to_mono(&data), target_sr);
                    let peak_after = peak_abs(&data) as f64;
                    packs.push(Pack {
                        path: src.clone(),
                        source_path: src,
                        name: stem,
                        rel_dir: rel_dir.clone(),
                        samples: data,
                        samplerate: target_sr,
                        duration_s: dur,
                        source_rate: src_sr,
                        source_channels: src_ch,
                        peak_dbfs: db(peak_after.max(1e-12)),
                        rms_dbfs: rms_after,
                        orig_rms_dbfs: rms0,
                        gain_db,
                        short: dur < min_seconds,
                        adapted: false,
                        no_voice: rms_after.is_none(),
                    });
                }
                Err(e) => errs.push(format!("{fname}：{e}")),
            }
        }
    }

    if man_dirty {
        save_manifest(&adapt_dir, &man);
    } else if adapt {
        // 未改动也刷一次 manifest mtime，让 LRU 淘汰按最近使用排序
        let _ = fs::write(adapt_dir.join(MANIFEST_NAME), fs::read_to_string(adapt_dir.join(MANIFEST_NAME)).unwrap_or_default());
    }
    if adapt {
        prune_adapt_caches(&adapt_root, &key);
    }
    (packs, errs, dir_errs)
}

/// 读取单声道归一化波形柱峰值数组（用于波形剪辑器）。
pub fn load_waveform_peaks(src_path: &Path, columns: usize) -> anyhow::Result<(Vec<f32>, f64)> {
    let (stereo, sr, _) = decode_audio_stereo(src_path)?;
    let mono = stereo_to_mono(&stereo);
    let dur = mono.len() as f64 / sr as f64;
    if mono.is_empty() || columns == 0 {
        return Ok((Vec::new(), dur));
    }
    let cols = columns.max(1);
    let mut peaks = Vec::with_capacity(cols);
    let n = mono.len();
    for i in 0..cols {
        let a = i * n / cols;
        let b = ((i + 1) * n / cols).max(a + 1).min(n);
        let p = mono[a..b].iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        peaks.push(p);
    }
    let global_max = peaks.iter().copied().fold(0.0_f32, f32::max).max(1e-6);
    for p in peaks.iter_mut() {
        *p = (*p / global_max).clamp(0.0, 1.0);
    }
    Ok((peaks, dur))
}

fn unique_dst(packs_dir: &Path, stem: &str) -> PathBuf {
    let clean: String = stem
        .chars()
        .map(|c| if matches!(c, '\u{5c}' | '/' | ':' | '*' | '?' | '\u{22}' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let clean = clean.trim();
    let base = if clean.is_empty() { "语音包" } else { clean };
    let mut dst = packs_dir.join(format!("{base}.wav"));
    let mut n = 2usize;
    while dst.exists() {
        dst = packs_dir.join(format!("{base}_{n}.wav"));
        n += 1;
    }
    dst
}

pub fn import_pack(src_path: &Path, packs_dir: &Path) -> anyhow::Result<PathBuf> {
    if !src_path.is_file() {
        anyhow::bail!("文件不存在：{}", src_path.display());
    }
    fs::create_dir_all(packs_dir)?;
    let stem = src_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let dst = unique_dst(packs_dir, &stem);
    let ext = src_path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if ext == "wav" {
        fs::copy(src_path, &dst)?;
    } else {
        let (stereo, sr, _) = decode_audio_stereo(src_path)?;
        write_wav_pcm16(&dst, &stereo, sr)?;
    }
    Ok(dst)
}

pub fn trim_wav_to_new(
    src_path: &Path,
    packs_dir: &Path,
    start_s: f64,
    end_s: f64,
    fade_ms: f64,
) -> anyhow::Result<(PathBuf, f64)> {
    let (stereo, sr, _) = decode_audio_stereo(src_path)?;
    let total_frames = stereo.len() / 2;
    let dur = total_frames as f64 / sr as f64;
    let s = start_s.clamp(0.0, dur);
    let e = end_s.clamp(0.0, dur);
    if e - s < 0.05 {
        anyhow::bail!("裁剪区间太短（至少 0.05 秒）");
    }
    let a = (s * sr as f64).round() as usize;
    let b = (e * sr as f64).round() as usize;
    let b = b.min(total_frames).max(a);
    let mut seg = stereo[a * 2..b * 2].to_vec();
    let frames = seg.len() / 2;
    let fade = (sr as f64 * fade_ms / 1000.0).round() as usize;
    if fade > 0 && frames > 2 * fade {
        for i in 0..fade {
            let g = i as f32 / fade as f32;
            seg[i * 2] *= g;
            seg[i * 2 + 1] *= g;
            let ri = frames - 1 - i;
            seg[ri * 2] *= g;
            seg[ri * 2 + 1] *= g;
        }
    }
    let stem = src_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let ts = Local::now().format("%H%M%S");
    let dst = unique_dst(packs_dir, &format!("{stem}_剪辑{ts}"));
    write_wav_pcm16(&dst, &seg, sr)?;
    Ok((dst, frames as f64 / sr as f64))
}

pub fn slice_stereo_samples(stereo: &[f32], sr: u32, start_s: f64, end_s: f64) -> Vec<f32> {
    let total = stereo.len() / 2;
    let a = ((start_s.max(0.0)) * sr as f64).round() as usize;
    let b = ((end_s.max(0.0)) * sr as f64).round() as usize;
    let a = a.min(total);
    let b = b.min(total);
    if b <= a {
        return Vec::new();
    }
    stereo[a * 2..b * 2].to_vec()
}


/// ZIP 导入预览行：设计师要的清单形状。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ZipItemDto {
    pub entry: String,
    pub file_name: String,
    pub format: String,
    pub duration_s: f64,
    pub supported: bool,
    pub reason: String,
    pub suggested_name: String,
    /// ZIP 内子目录 → 导入后的相对子文件夹（最多 3 层；无子目录为空串）。
    pub rel_dir: String,
}

/// ZIP 条目路径 → 相对子目录（最多 3 层摊平）。含 ..、绝对路径、盘符 → Err("路径非法")。
pub fn zip_rel_dir(entry_name: &str) -> Result<String, String> {
    let norm = entry_name.replace('\\', "/");
    if norm.starts_with('/') {
        return Err("路径非法".into());
    }
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|s| *s == "..") {
        return Err("路径非法".into());
    }
    if parts.len() <= 1 {
        return Ok(String::new());
    }
    let dirs = &parts[..parts.len() - 1];
    if dirs[0].contains(':') {
        return Err("路径非法".into());
    }
    let mut out: Vec<String> = Vec::new();
    for seg in dirs.iter().take(3) {
        let clean = sanitize_stem(seg);
        if !clean.is_empty() && clean != "未命名" {
            out.push(clean);
        }
    }
    Ok(out.join("/"))
}

pub fn sanitize_stem(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .trim_end_matches(".wav")
        .trim_end_matches(".WAV")
        .chars()
        .map(|c| if matches!(c, '\u{5c}' | '/' | ':' | '*' | '?' | '\u{22}' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim().to_string();
    if cleaned.is_empty() { "未命名".to_string() } else { cleaned }
}

/// 打开 zip，列出条目并试解码取时长。坏条目不整体失败：逐行给原因。
pub fn zip_preview(zip_path: &Path) -> anyhow::Result<Vec<ZipItemDto>> {
    let file = fs::File::open(zip_path)?;
    let mut z = zip::ZipArchive::new(file)?;
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut entry = z.by_index(i)?;
        let name = entry.name().to_string();
        let base = name.rsplit('/').next().unwrap_or(&name).to_string();
        if entry.is_dir() || base.starts_with('.') || base.ends_with(".DS_Store") {
            continue;
        }
        let ext = base.rsplit('.').next().unwrap_or("").to_lowercase();
        let stem = base.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or_else(|| base.clone());
        let mut item = ZipItemDto {
            entry: name.clone(),
            file_name: base.clone(),
            format: ext.clone(),
            duration_s: 0.0,
            supported: false,
            reason: String::new(),
            suggested_name: sanitize_stem(&stem),
            rel_dir: String::new(),
        };
        match zip_rel_dir(&name) {
            Ok(d) => item.rel_dir = d,
            Err(e) => {
                item.supported = false;
                item.reason = e;
                out.push(item);
                continue;
            }
        }
        if !matches!(ext.as_str(), "wav" | "mp3" | "flac" | "ogg" | "m4a") {
            item.reason = format!("不支持的格式 .{ext}");
            out.push(item);
            continue;
        }
        let mut buf = Vec::new();
        if entry.read_to_end(&mut buf).is_err() {
            item.reason = "读取条目失败（文件可能损坏）".into();
            out.push(item);
            continue;
        }
        let tmp = std::env::temp_dir().join(format!("hosplayer_zip_{}_{}", std::process::id(), base));
        if fs::write(&tmp, &buf).is_err() {
            item.reason = "临时解码文件写入失败".into();
            out.push(item);
            continue;
        }
        match decode_audio_stereo(&tmp) {
            Ok((stereo, sr, _)) => {
                item.duration_s = stereo.len() as f64 / 2.0 / sr.max(1) as f64;
                item.supported = true;
            }
            Err(e) => {
                item.reason = format!("无法解码（{e}）");
            }
        }
        let _ = fs::remove_file(&tmp);
        out.push(item);
    }
    Ok(out)
}

/// 把 zip 里单个条目按指定名导入 packs/（解码转 wav，与现有 import_pack 同链）。
pub fn zip_import_entry(zip_path: &Path, entry_name: &str, import_name: &str, packs_dir: &Path) -> anyhow::Result<PathBuf> {
    let file = fs::File::open(zip_path)?;
    let mut z = zip::ZipArchive::new(file)?;
    let mut entry = z.by_name(entry_name).map_err(|e| anyhow::anyhow!("条目不存在：{e}"))?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf)?;
    let ext = entry_name.rsplit('.').next().unwrap_or("wav").to_lowercase();
    let tmp = std::env::temp_dir().join(format!("hosplayer_zip_{}.{}", std::process::id(), if ext.is_empty() { "wav".to_string() } else { ext }));
    fs::write(&tmp, &buf)?;
    fs::create_dir_all(packs_dir)?;
    let dst = unique_dst(packs_dir, &sanitize_stem(import_name));
    if entry_name.to_lowercase().ends_with(".wav") {
        fs::copy(&tmp, &dst)?;
    } else {
        let (stereo, sr, _) = decode_audio_stereo(&tmp)?;
        write_wav_pcm16(&dst, &stereo, sr)?;
    }
    let _ = fs::remove_file(&tmp);
    Ok(dst)
}

#[cfg(test)]
mod dir_tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hosplayer_test_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_wav(path: &Path, frames: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames {
            w.write_sample(0i16).unwrap();
            w.write_sample(0i16).unwrap();
        }
        w.finalize().unwrap();
    }

    #[test]
    fn fallback_existing_dir_walks_up() {
        let root = tmp_dir("fallback");
        fs::create_dir_all(root.join("A/B/C")).unwrap();
        assert_eq!(fallback_existing_dir(&root, "A/B/C"), ("A/B/C".to_string(), false));
        // C 被外部删掉 → 回到最近的 A/B，而不是一律甩回根
        fs::remove_dir_all(root.join("A/B/C")).unwrap();
        assert_eq!(fallback_existing_dir(&root, "A/B/C"), ("A/B".to_string(), true));
        // A/B 也没了 → 回 A
        fs::remove_dir_all(root.join("A/B")).unwrap();
        assert_eq!(fallback_existing_dir(&root, "A/B/C"), ("A".to_string(), true));
        // A 也没了 → 回根
        fs::remove_dir_all(root.join("A")).unwrap();
        assert_eq!(fallback_existing_dir(&root, "A/B/C"), (String::new(), true));
        // 本来就在根：不触发回退（不弹 toast）
        assert_eq!(fallback_existing_dir(&root, ""), (String::new(), false));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn count_recursive_counts_all_depths() {
        let root = tmp_dir("countrec");
        fs::create_dir_all(root.join("抖音/搞笑/深")).unwrap();
        write_wav(&root.join("抖音/a.wav"), 400);
        write_wav(&root.join("抖音/搞笑/b.wav"), 400);
        write_wav(&root.join("抖音/搞笑/深/c.wav"), 400);
        fs::write(root.join("抖音/说明.txt"), b"x").unwrap();
        let (packs, subdirs) = count_recursive(&root.join("抖音"));
        assert_eq!(packs, 3);
        assert_eq!(subdirs, 2); // 搞笑 + 深；.txt 不计
        let empty = tmp_dir("countempty");
        assert_eq!(count_recursive(&empty), (0, 0));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn rename_dir_on_disk_keeps_natural_order_and_counts() {
        let root = tmp_dir("rename");
        fs::create_dir_all(root.join("b目录")).unwrap();
        fs::create_dir_all(root.join("a目录")).unwrap();
        write_wav(&root.join("a目录/歌.wav"), 400);
        // 模拟 rename_dir 的磁盘操作：b目录 -> c目录
        fs::rename(root.join("b目录"), root.join("c目录")).unwrap();
        let dirs = list_dirs(&root, "");
        let names: Vec<&str> = dirs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(names, vec!["a目录", "c目录"]); // 自然序，不靠置顶
        assert_eq!(dirs[0].count, 1);
        assert_eq!(dirs[1].count, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_rel_dir_rules() {
        assert_eq!(zip_rel_dir("a.mp3").unwrap(), "");
        assert_eq!(zip_rel_dir("抖音/搞笑/x.mp3").unwrap(), "抖音/搞笑");
        // 超过 3 层摊到第 3 层
        assert_eq!(zip_rel_dir("a/b/c/d/e/x.mp3").unwrap(), "a/b/c");
        // 反斜杠也当分隔符
        assert_eq!(zip_rel_dir("抖音\\搞笑\\x.mp3").unwrap(), "抖音/搞笑");
        // 路径非法：.. / 绝对路径 / 盘符
        assert_eq!(zip_rel_dir("../evil.mp3"), Err("路径非法".to_string()));
        assert_eq!(zip_rel_dir("ok/../evil.mp3"), Err("路径非法".to_string()));
        assert_eq!(zip_rel_dir("/abs/x.mp3"), Err("路径非法".to_string()));
        assert_eq!(zip_rel_dir("C:/win/x.mp3"), Err("路径非法".to_string()));
    }

    #[test]
    fn list_dirs_counts_and_empty() {
        let root = tmp_dir("dirs");
        fs::create_dir_all(root.join("抖音/搞笑")).unwrap();
        fs::create_dir_all(root.join("空目录")).unwrap();
        write_wav(&root.join("抖音/a.wav"), 400);
        write_wav(&root.join("抖音/搞笑/b.wav"), 400);

        let dirs = list_dirs(&root, "");
        assert_eq!(dirs.len(), 2);
        let dou = dirs.iter().find(|d| d.name == "抖音").unwrap();
        assert_eq!(dou.path, "抖音");
        assert_eq!(dou.count, 2); // 递归计数（含子目录）
        let empty = dirs.iter().find(|d| d.name == "空目录").unwrap();
        assert_eq!(empty.count, 0);

        let sub = list_dirs(&root, "抖音");
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].path, "抖音/搞笑");
        assert_eq!(sub[0].count, 1);

        // 不存在的目录（外部删除后的场景）：返回空，不 panic
        assert!(list_dirs(&root, "不存在").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_preview_and_import_with_subdir() {
        let root = tmp_dir("zip");
        let wav = root.join("src.wav");
        write_wav(&wav, 800);
        let zpath = root.join("t.zip");
        {
            let f = fs::File::create(&zpath).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opt = zip::write::SimpleFileOptions::default();
            let bytes = fs::read(&wav).unwrap();
            for name in ["抖音/搞笑/歌.m4a", "../evil.wav", "a/b/c/d/e/deep.wav"] {
                zw.start_file(name, opt).unwrap();
                std::io::Write::write_all(&mut zw, &bytes).unwrap();
            }
            zw.finish().unwrap();
        }
        let items = zip_preview(&zpath).unwrap();
        let sub = items.iter().find(|i| i.entry == "抖音/搞笑/歌.m4a").unwrap();
        assert!(sub.supported, "子目录条目应可导入: {}", sub.reason);
        assert_eq!(sub.rel_dir, "抖音/搞笑");
        let evil = items.iter().find(|i| i.entry == "../evil.wav").unwrap();
        assert!(!evil.supported);
        assert_eq!(evil.reason, "路径非法");
        let deep = items.iter().find(|i| i.entry == "a/b/c/d/e/deep.wav").unwrap();
        assert_eq!(deep.rel_dir, "a/b/c");

        // 导入到「当前目录/抖音/搞笑」：目录自动建出来
        let cur = root.join("packs");
        let target = cur.join(&sub.rel_dir);
        let dst = zip_import_entry(&zpath, "抖音/搞笑/歌.m4a", &sub.suggested_name, &target).unwrap();
        assert!(dst.is_file());
        assert_eq!(dst.file_name().unwrap().to_string_lossy(), "歌.wav");
        // 同名再导一次：加数字后缀，不覆盖
        let dst2 = zip_import_entry(&zpath, "抖音/搞笑/歌.m4a", &sub.suggested_name, &target).unwrap();
        assert_ne!(dst, dst2);
        assert_eq!(dst2.file_name().unwrap().to_string_lossy(), "歌_2.wav");

        let dirs = list_dirs(&cur, "");
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, "抖音");
        assert_eq!(dirs[0].count, 2);
        let _ = fs::remove_dir_all(&root);
    }
}
