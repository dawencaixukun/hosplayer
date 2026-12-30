//! 本地 AI 人声去混响 / 去回响（纯 Rust + `ort` + `rustfft`，零 Python 依赖）。
//! 使用同目录 `onnxruntime.dll` 与 `models/UVR-DeEcho-DeReverb.onnx`（4band_v3 VR 架构）。
use crate::packs;
use ort::ep::directml::{DirectML, PerformancePreference};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use rustfft::{num_complex::Complex, FftPlanner};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ORT_ENV: OnceLock<Result<Environment, String>> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
struct BandParam {
    sr: u32,
    hl: usize,
    n_fft: usize,
    crop_start: usize,
    crop_stop: usize,
    #[serde(default)]
    hpf_start: Option<usize>,
    #[serde(default)]
    hpf_stop: Option<usize>,
    #[serde(default)]
    lpf_start: Option<usize>,
    #[serde(default)]
    lpf_stop: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
struct SepMeta {
    sample_rate: u32,
    band_params: BTreeMap<String, BandParam>,
}

pub(crate) fn ensure_ort_env(data_root: &Path) -> anyhow::Result<&'static Environment> {
    let res = ORT_ENV.get_or_init(|| {
        let mut candidates = vec![data_root.join("onnxruntime.dll")];
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("onnxruntime.dll"));
            }
        }
        let dll = candidates
            .into_iter()
            .find(|p| p.is_file())
            .ok_or_else(|| "未找到 onnxruntime.dll（请放在程序同目录）".to_string())?;
        let builder = ort::init_from(&dll).map_err(|e| format!("加载 onnxruntime.dll 失败：{e}"))?;
        builder.build().map_err(|e| format!("初始化 ONNX 运行环境失败：{e}"))
    });
    match res {
        Ok(env) => Ok(env),
        Err(e) => anyhow::bail!("{e}"),
    }
}

pub fn resolve_model_path(data_root: &Path) -> Option<PathBuf> {
    let mut candidates = vec![data_root.join("models").join("UVR-DeEcho-DeReverb.onnx")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("models").join("UVR-DeEcho-DeReverb.onnx"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn resolve_vocal_model_path(data_root: &Path) -> Option<PathBuf> {
    let mut candidates = vec![data_root.join("models").join("Kim_Vocal_2.onnx")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("models").join("Kim_Vocal_2.onnx"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub(crate) fn fft_resample_1d(x: &[f32], sr_in: u32, sr_out: u32) -> Vec<f32> {
    if sr_in == sr_out || x.is_empty() {
        return x.to_vec();
    }
    let n_in = x.len();
    let n_out = ((n_in as f64) * (sr_out as f64) / (sr_in as f64)).round().max(1.0) as usize;
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n_in);
    let inv = planner.plan_fft_inverse(n_out);
    let mut inp: Vec<Complex<f64>> = x.iter().map(|&v| Complex::new(v as f64, 0.0)).collect();
    fwd.process(&mut inp);

    let mut out = vec![Complex::new(0.0, 0.0); n_out];
    let m = (n_in / 2).min(n_out / 2);
    for k in 0..=m {
        if k < n_in && k < n_out {
            out[k] = inp[k];
        }
    }
    for k in 1..m {
        out[n_out - k] = inp[n_in - k];
    }
    inv.process(&mut out);
    let scale = 1.0 / (n_in as f64);
    out.into_iter().map(|c| (c.re * scale) as f32).collect()
}

fn resample_stereo(l: &[f32], r: &[f32], sr_in: u32, sr_out: u32) -> (Vec<f32>, Vec<f32>) {
    (fft_resample_1d(l, sr_in, sr_out), fft_resample_1d(r, sr_in, sr_out))
}

fn reflect_index(idx: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let period = (len as isize - 1) * 2;
    let mut m = idx.rem_euclid(period);
    if m >= len as isize {
        m = period - m;
    }
    m as usize
}

fn periodic_hann(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos()))
        .collect()
}

/// STFT: 返回 `(freq_bins, n_frames)` 行优先布局 `[f * n_frames + t]`。
fn stft_1d(x: &[f32], n_fft: usize, hop: usize) -> (Vec<Complex<f32>>, usize, usize) {
    let pad = n_fft / 2;
    let padded_len = x.len() + 2 * pad;
    let n_frames = if padded_len >= n_fft {
        1 + (padded_len - n_fft) / hop
    } else {
        1
    };
    let n_bins = n_fft / 2 + 1;
    let win = periodic_hann(n_fft);
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(n_fft);
    let mut spec = vec![Complex::new(0.0_f32, 0.0_f32); n_bins * n_frames];
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); n_fft];

    for t in 0..n_frames {
        let base = (t * hop) as isize - pad as isize;
        for i in 0..n_fft {
            let src_i = reflect_index(base + i as isize, x.len());
            buf[i] = Complex::new(x[src_i] * win[i], 0.0);
        }
        fwd.process(&mut buf);
        for f in 0..n_bins {
            spec[f * n_frames + t] = buf[f];
        }
    }
    (spec, n_bins, n_frames)
}

fn istft_1d(spec: &[Complex<f32>], n_bins: usize, n_frames: usize, n_fft: usize, hop: usize, target_len: usize) -> Vec<f32> {
    let pad = n_fft / 2;
    let win = periodic_hann(n_fft);
    let out_len = n_frames.saturating_sub(1) * hop + n_fft;
    let mut acc = vec![0.0_f32; out_len];
    let mut wsum = vec![0.0_f32; out_len];
    let mut planner = FftPlanner::<f32>::new();
    let inv = planner.plan_fft_inverse(n_fft);
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); n_fft];
    let norm = 1.0_f32 / n_fft as f32;

    for t in 0..n_frames {
        buf[0] = spec[t];
        for f in 1..n_bins.saturating_sub(1) {
            let v = spec[f * n_frames + t];
            buf[f] = v;
            buf[n_fft - f] = v.conj();
        }
        if n_fft % 2 == 0 && n_bins > 1 {
            buf[n_fft / 2] = Complex::new(spec[(n_bins - 1) * n_frames + t].re, 0.0);
        }
        inv.process(&mut buf);
        let a = t * hop;
        for i in 0..n_fft {
            let w = win[i];
            acc[a + i] += buf[i].re * norm * w;
            wsum[a + i] += w * w;
        }
    }

    let mut out = vec![0.0_f32; target_len];
    for i in 0..target_len {
        let p = pad + i;
        if p < out_len {
            let ws = wsum[p];
            out[i] = if ws > 1e-8 { acc[p] / ws } else { 0.0 };
        }
    }
    out
}

fn band_crossover_mask(n_bins: usize, bp: &BandParam) -> Vec<f32> {
    let mut m = vec![1.0_f32; n_bins];
    if let (Some(hs), Some(he)) = (bp.hpf_start, bp.hpf_stop) {
        let lo = hs.min(he).min(n_bins);
        let hi = hs.max(he).min(n_bins);
        for v in m.iter_mut().take(lo) {
            *v = 0.0;
        }
        if hi > lo {
            let span = (hi - lo) as f32;
            for (k, v) in m[lo..hi].iter_mut().enumerate() {
                *v *= k as f32 / span;
            }
        }
    }
    if let (Some(ls), Some(le)) = (bp.lpf_start, bp.lpf_stop) {
        let lo = ls.min(le).min(n_bins);
        let hi = ls.max(le).min(n_bins);
        if hi > lo {
            let span = (hi - lo) as f32;
            for (k, v) in m[lo..hi].iter_mut().enumerate() {
                *v *= 1.0 - (k as f32 / span);
            }
        }
        for v in m.iter_mut().skip(hi) {
            *v = 0.0;
        }
    }
    m
}

fn default_meta() -> SepMeta {
    let mut m = BTreeMap::new();
    m.insert("1".into(), BandParam { sr: 7350, hl: 80, n_fft: 640, crop_start: 0, crop_stop: 85, hpf_start: None, hpf_stop: None, lpf_start: Some(25), lpf_stop: Some(53) });
    m.insert("2".into(), BandParam { sr: 7350, hl: 80, n_fft: 320, crop_start: 4, crop_stop: 87, hpf_start: Some(25), hpf_stop: Some(12), lpf_start: Some(31), lpf_stop: Some(62) });
    m.insert("3".into(), BandParam { sr: 14700, hl: 160, n_fft: 512, crop_start: 17, crop_stop: 216, hpf_start: Some(48), hpf_stop: Some(24), lpf_start: Some(139), lpf_stop: Some(210) });
    m.insert("4".into(), BandParam { sr: 44100, hl: 480, n_fft: 960, crop_start: 78, crop_stop: 383, hpf_start: Some(130), hpf_stop: Some(86), lpf_start: None, lpf_stop: None });
    SepMeta { sample_rate: 44100, band_params: m }
}

fn read_sep_meta(sess: &Session) -> SepMeta {
    if let Ok(meta) = sess.metadata() {
        if let Some(val) = meta.custom("sep_meta") {
            if let Ok(parsed) = serde_json::from_str::<SepMeta>(&val) {
                return parsed;
            }
        }
    }
    default_meta()
}

fn try_dml_session(
    env: &Environment,
    model_path: &Path,
    pref: PerformancePreference,
) -> Result<Session, String> {
    let dml_ep = DirectML::default().with_performance_preference(pref).build();
    Session::builder(env)
        .map_err(|e| e.to_string())?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| e.to_string())?
        .with_parallel_execution(false)
        .map_err(|e| e.to_string())?
        .with_memory_pattern(false)
        .map_err(|e| e.to_string())?
        .with_execution_providers([dml_ep])
        .map_err(|e| e.to_string())?
        .commit_from_file(model_path)
        .map_err(|e| e.to_string())
}

pub(crate) fn build_ai_session(
    env: &Environment,
    model_path: &Path,
    ai_device: &str,
) -> anyhow::Result<(Session, &'static str)> {
    match ai_device {
        "cpu" => {}
        "igpu" => {
            if let Ok(sess) = try_dml_session(env, model_path, PerformancePreference::MinimumPower) {
                return Ok((sess, "核显"));
            }
        }
        _ => {
            if let Ok(sess) = try_dml_session(env, model_path, PerformancePreference::HighPerformance) {
                return Ok((sess, "独显"));
            }
            if let Ok(sess) = try_dml_session(env, model_path, PerformancePreference::MinimumPower) {
                return Ok((sess, "核显"));
            }
        }
    }

    // CPU 模式或 GPU 不可用时回退 CPU，限制线程数避免拉满全部核心导致系统卡顿
    let cpu_sess = Session::builder(env)
        .map_err(|e| anyhow::anyhow!("创建推理会话失败：{e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow::anyhow!("设置图优化级别失败：{e}"))?
        .with_intra_threads(4)
        .map_err(|e| anyhow::anyhow!("设置 CPU 线程数失败：{e}"))?
        .with_memory_pattern(false)
        .map_err(|e| anyhow::anyhow!("设置内存模式失败：{e}"))?
        .commit_from_file(model_path)
        .map_err(|e| anyhow::anyhow!("加载模型失败：{e}"))?;
    Ok((cpu_sess, "CPU"))
}

fn single_pass(
    l_in: &[f32],
    r_in: &[f32],
    sr: u32,
    sess: &mut Session,
    meta: &SepMeta,
    in_scale: f32,
    pow_k: f32,
    sub: f32,
    pass_idx: usize,
    total_passes: usize,
    accel: &str,
    progress: &dyn Fn(f32, String),
) -> anyhow::Result<(Vec<f32>, Vec<f32>)> {
    let orig_len = l_in.len().min(r_in.len());
    let model_sr = meta.sample_rate;
    let target_len_44 = ((orig_len as f64) * (model_sr as f64) / (sr as f64)).round().max(1.0) as usize;
    let peak_in = l_in
        .iter()
        .chain(r_in.iter())
        .map(|s| s.abs())
        .fold(0.0_f32, f32::max);
    let scale = if peak_in > 1e-6 { 1.0 / peak_in } else { 1.0 };

    let l_norm: Vec<f32> = l_in[..orig_len].iter().map(|s| s * scale).collect();
    let r_norm: Vec<f32> = r_in[..orig_len].iter().map(|s| s * scale).collect();
    let (l44, r44) = resample_stereo(&l_norm, &r_norm, sr, model_sr);

    let mut keys: Vec<(&String, &BandParam)> = meta.band_params.iter().collect();
    keys.sort_by_key(|(k, _)| k.parse::<u32>().unwrap_or(0));

    // 多频带 STFT
    let mut band_specs_l = Vec::with_capacity(keys.len());
    let mut band_specs_r = Vec::with_capacity(keys.len());
    let mut min_frames = usize::MAX;
    for (_, bp) in &keys {
        let (bl, br) = if bp.sr == model_sr {
            (l44.clone(), r44.clone())
        } else {
            resample_stereo(&l44, &r44, model_sr, bp.sr)
        };
        let (sl, _, fl) = stft_1d(&bl, bp.n_fft, bp.hl);
        let (sr_s, _, fr) = stft_1d(&br, bp.n_fft, bp.hl);
        min_frames = min_frames.min(fl).min(fr);
        band_specs_l.push((sl, fl));
        band_specs_r.push((sr_s, fr));
    }
    let total_t = if min_frames == usize::MAX { 0 } else { min_frames };
    if total_t == 0 {
        return Ok((l_in.to_vec(), r_in.to_vec()));
    }

    // 拼接 4 频带频谱 [2, 672, total_t]
    let n_bins: usize = keys.iter().map(|(_, bp)| bp.crop_stop - bp.crop_start).sum();
    let target_bins = n_bins + 1; // 673
    let win_t = 512usize;
    let mut x_l = vec![Complex::new(0.0_f32, 0.0_f32); n_bins * total_t];
    let mut x_r = vec![Complex::new(0.0_f32, 0.0_f32); n_bins * total_t];
    let mut max_mag = 0.0_f32;
    let mut offset = 0usize;

    for (bi, (_, bp)) in keys.iter().enumerate() {
        let (ref sl, fl) = band_specs_l[bi];
        let (ref sr_s, fr) = band_specs_r[bi];
        let nb = bp.crop_stop - bp.crop_start;
        for f in 0..nb {
            let src_f = bp.crop_start + f;
            let dst_row = (offset + f) * total_t;
            for t in 0..total_t {
                let vl = sl[src_f * fl + t];
                let vr = sr_s[src_f * fr + t];
                x_l[dst_row + t] = vl;
                x_r[dst_row + t] = vr;
                let ml = vl.norm();
                let mr = vr.norm();
                if ml > max_mag {
                    max_mag = ml;
                }
                if mr > max_mag {
                    max_mag = mr;
                }
            }
        }
        offset += nb;
    }

    let inv_norm = in_scale / max_mag.max(1e-8);
    let mut mask_l = vec![0.0_f32; n_bins * total_t];
    let mut mask_r = vec![0.0_f32; n_bins * total_t];
    let mut wacc = vec![0.0_f32; total_t];

    let step = win_t / 2;
    let fade = 64usize;
    let mut starts: Vec<usize> = if total_t <= win_t {
        vec![0]
    } else {
        let mut s: Vec<usize> = (0..=(total_t - win_t)).step_by(step).collect();
        if *s.last().unwrap() + win_t < total_t {
            s.push(total_t - win_t);
        }
        s
    };
    if starts.is_empty() {
        starts.push(0);
    }

    let total_chunks = starts.len();
    for (ci, &st) in starts.iter().enumerate() {
        let base_p = pass_idx as f32 / total_passes as f32;
        let step_p = (ci as f32 / total_chunks.max(1) as f32) / total_passes as f32;
        progress(
            (base_p + step_p).clamp(0.0, 0.99),
            format!("正在 AI 去回响 [{accel}] ({}/{})…", pass_idx + 1, total_passes),
        );

        let mut chunk = vec![0.0_f32; 2 * target_bins * win_t];
        let copy_t = total_t.saturating_sub(st).min(win_t);
        for f in 0..n_bins {
            let src_row = f * total_t + st;
            let dst_l = f * win_t;
            let dst_r = (target_bins + f) * win_t;
            for t in 0..copy_t {
                chunk[dst_l + t] = x_l[src_row + t].norm() * inv_norm;
                chunk[dst_r + t] = x_r[src_row + t].norm() * inv_norm;
            }
        }

        let input_tensor = Tensor::from_array(([1usize, 2, target_bins, win_t], chunk))?;
        let outputs = sess.run(ort::inputs![input_tensor])?;
        let (_shape, pred) = outputs[0].try_extract_tensor::<f32>()?;

        for t in 0..copy_t {
            let mut w = 1.0_f32;
            if total_chunks > 1 {
                if ci > 0 && t < fade {
                    w = t as f32 / fade as f32;
                } else if ci + 1 < total_chunks && t + fade >= copy_t {
                    w = (copy_t - 1 - t) as f32 / fade as f32;
                }
            }
            wacc[st + t] += w;
            for f in 0..n_bins {
                let dst = f * total_t + st + t;
                let pl = pred[f * win_t + t];
                let pr = pred[(target_bins + f) * win_t + t];
                mask_l[dst] += pl * w;
                mask_r[dst] += pr * w;
            }
        }
    }

    // 应用柔和去混响掩码并保持原始相位
    let denom_sub = (1.0 - sub).max(1e-4);
    for f in 0..n_bins {
        let row = f * total_t;
        for t in 0..total_t {
            let wt = wacc[t].max(1e-8);
            let ml = (mask_l[row + t] / wt).clamp(0.0, 1.0);
            let mr = (mask_r[row + t] / wt).clamp(0.0, 1.0);
            let gl = ((ml - sub) / denom_sub).clamp(0.0, 1.0).powf(pow_k);
            let gr = ((mr - sub) / denom_sub).clamp(0.0, 1.0).powf(pow_k);
            x_l[row + t] *= gl;
            x_r[row + t] *= gr;
        }
    }

    // 4 频带交叉滤波 + iSTFT 重建回 44.1kHz -> 原始采样率
    let mut out_l44 = vec![0.0_f32; target_len_44];
    let mut out_r44 = vec![0.0_f32; target_len_44];
    let mut off = 0usize;
    for (_, bp) in &keys {
        let nb = bp.crop_stop - bp.crop_start;
        let n_full = bp.n_fft / 2 + 1;
        let mut fl = vec![Complex::new(0.0_f32, 0.0_f32); n_full * total_t];
        let mut fr = vec![Complex::new(0.0_f32, 0.0_f32); n_full * total_t];
        let mask = band_crossover_mask(n_full, bp);
        for f in 0..nb {
            let dst_f = bp.crop_start + f;
            let mg = mask[dst_f];
            let src_row = (off + f) * total_t;
            let dst_row = dst_f * total_t;
            for t in 0..total_t {
                fl[dst_row + t] = x_l[src_row + t] * mg;
                fr[dst_row + t] = x_r[src_row + t] * mg;
            }
        }
        off += nb;
        let b_len = ((target_len_44 as f64) * (bp.sr as f64) / (model_sr as f64)).round().max(1.0) as usize;
        let bl = istft_1d(&fl, n_full, total_t, bp.n_fft, bp.hl, b_len);
        let br = istft_1d(&fr, n_full, total_t, bp.n_fft, bp.hl, b_len);
        let (rl, rr) = if bp.sr == model_sr {
            (bl, br)
        } else {
            resample_stereo(&bl, &br, bp.sr, model_sr)
        };
        let take = target_len_44.min(rl.len()).min(rr.len());
        for i in 0..take {
            out_l44[i] += rl[i];
            out_r44[i] += rr[i];
        }
    }

    let (mut l_out, mut r_out) = resample_stereo(&out_l44, &out_r44, model_sr, sr);
    l_out.truncate(orig_len);
    r_out.truncate(orig_len);
    for s in l_out.iter_mut().chain(r_out.iter_mut()) {
        *s /= scale;
    }
    Ok((l_out, r_out))
}

fn unique_dereverb_dst(packs_dir: &Path, stem: &str) -> PathBuf {
    let base = format!("{stem}_去回响");
    let mut dst = packs_dir.join(format!("{base}.wav"));
    let mut n = 2usize;
    while dst.exists() {
        dst = packs_dir.join(format!("{base}_{n}.wav"));
        n += 1;
    }
    dst
}

pub fn dereverb_file(
    data_root: &Path,
    src_path: &Path,
    packs_dir: &Path,
    ai_device: &str,
    progress: impl Fn(f32, String),
) -> anyhow::Result<PathBuf> {
    let env = ensure_ort_env(data_root)?;
    let model_path = resolve_model_path(data_root)
        .ok_or_else(|| anyhow::anyhow!("未找到去回响模型 models/UVR-DeEcho-DeReverb.onnx"))?;

    progress(0.02, "正在加载 AI 去回响模型…".into());
    let (mut sess, accel) = build_ai_session(env, &model_path, ai_device)?;
    let meta = read_sep_meta(&sess);

    let (stereo, sr, _) = packs::decode_audio_stereo(src_path)?;
    let frames = stereo.len() / 2;
    let mut cur_l = Vec::with_capacity(frames);
    let mut cur_r = Vec::with_capacity(frames);
    for ch in stereo.chunks_exact(2) {
        cur_l.push(ch[0]);
        cur_r.push(ch[1]);
    }

    let passes = 2usize;
    for p in 0..passes {
        let (nl, nr) = single_pass(&cur_l, &cur_r, sr, &mut sess, &meta, 0.25, 1.8, 0.08, p, passes, accel, &progress)?;
        cur_l = nl;
        cur_r = nr;
    }

    let pk = cur_l
        .iter()
        .chain(cur_r.iter())
        .map(|s| s.abs())
        .fold(0.0_f32, f32::max);
    let gain = if pk > 0.98 { 0.95 / pk } else { 1.0 };

    let stem = src_path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let dst = unique_dereverb_dst(packs_dir, &stem);
    let tmp = dst.with_extension("tmp.wav");
    fs::create_dir_all(packs_dir)?;
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&tmp, spec)?;
    for i in 0..cur_l.len().min(cur_r.len()) {
        writer.write_sample(((cur_l[i] * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16)?;
        writer.write_sample(((cur_r[i] * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16)?;
    }
    writer.finalize()?;
    fs::rename(&tmp, &dst)?;
    progress(1.0, "去回响完成".into());
    Ok(dst)
}

fn unique_vocal_dst(packs_dir: &Path, stem: &str) -> PathBuf {
    let base = format!("{stem}_纯人声");
    let mut dst = packs_dir.join(format!("{base}.wav"));
    let mut n = 2usize;
    while dst.exists() {
        dst = packs_dir.join(format!("{base}_{n}.wav"));
        n += 1;
    }
    dst
}

/// 纯 Rust MDX-Net 人声分离（`models/Kim_Vocal_2.onnx`, 63.67 MB）：
/// 同时剥离环境风声/车声/噪底和钢琴/鼓点等乐器伴奏，保留完整干声歌词。
pub fn extract_vocals_file(
    data_root: &Path,
    src_path: &Path,
    packs_dir: &Path,
    ai_device: &str,
    progress: impl Fn(f32, String),
) -> anyhow::Result<PathBuf> {
    const N_FFT: usize = 7680;
    const HOP: usize = 1024;
    const DIM_F: usize = 3072;
    const DIM_T: usize = 256;
    const MODEL_SR: u32 = 44100;
    const CHUNK_LEN: usize = (DIM_T - 1) * HOP; // 261120

    let env = ensure_ort_env(data_root)?;
    let model_path = resolve_vocal_model_path(data_root)
        .ok_or_else(|| anyhow::anyhow!("未找到人声提取模型 models/Kim_Vocal_2.onnx"))?;

    progress(0.02, "正在加载 AI 人声提取模型…".into());
    let (mut sess, accel) = build_ai_session(env, &model_path, ai_device)?;

    let (stereo, sr, _) = packs::decode_audio_stereo(src_path)?;
    let orig_len = stereo.len() / 2;
    let mut l_in = Vec::with_capacity(orig_len);
    let mut r_in = Vec::with_capacity(orig_len);
    for ch in stereo.chunks_exact(2) {
        l_in.push(ch[0]);
        r_in.push(ch[1]);
    }

    let peak_in = l_in
        .iter()
        .chain(r_in.iter())
        .map(|s| s.abs())
        .fold(0.0_f32, f32::max);
    let scale = if peak_in > 1e-6 { 0.9 / peak_in } else { 1.0 };
    for s in l_in.iter_mut().chain(r_in.iter_mut()) {
        *s *= scale;
    }

    let (l44, r44) = resample_stereo(&l_in, &r_in, sr, MODEL_SR);
    let n44 = l44.len().min(r44.len());

    let step = CHUNK_LEN * 3 / 4; // 25% overlap
    let fade = CHUNK_LEN - step;
    let mut pad_tail = if n44 < CHUNK_LEN {
        CHUNK_LEN - n44
    } else {
        let rem = (n44 - CHUNK_LEN) % step;
        if rem == 0 { 0 } else { step - rem }
    };
    if n44 == 0 {
        pad_tail = CHUNK_LEN;
    }
    let total_len = n44 + pad_tail;
    let mut mix_l = l44[..n44].to_vec();
    let mut mix_r = r44[..n44].to_vec();
    mix_l.resize(total_len, 0.0);
    mix_r.resize(total_len, 0.0);

    let mut cw = vec![1.0_f32; CHUNK_LEN];
    for i in 0..fade {
        let v = 0.5 * (1.0 - (std::f32::consts::PI * i as f32 / fade as f32).cos());
        cw[i] = v;
        cw[CHUNK_LEN - 1 - i] = v;
    }

    let mut acc_l = vec![0.0_f32; total_len];
    let mut acc_r = vec![0.0_f32; total_len];
    let mut wacc = vec![0.0_f32; total_len];

    let starts: Vec<usize> = (0..=(total_len.saturating_sub(CHUNK_LEN))).step_by(step).collect();
    let total_chunks = starts.len().max(1);
    let n_bins_full = N_FFT / 2 + 1;

    for (ci, &st) in starts.iter().enumerate() {
        let pct = 0.05 + 0.90 * (ci as f32 / total_chunks as f32);
        progress(pct, format!("正在提取纯人声 [{accel}] ({}/{})…", ci + 1, total_chunks));

        let (spec_l, _, fl) = stft_1d(&mix_l[st..st + CHUNK_LEN], N_FFT, HOP);
        let (spec_r, _, fr) = stft_1d(&mix_r[st..st + CHUNK_LEN], N_FFT, HOP);
        let copy_t = fl.min(fr).min(DIM_T);

        let mut inp = vec![0.0_f32; 4 * DIM_F * DIM_T];
        for f in 0..DIM_F {
            let row0 = f * DIM_T;
            let row1 = (DIM_F + f) * DIM_T;
            let row2 = (2 * DIM_F + f) * DIM_T;
            let row3 = (3 * DIM_F + f) * DIM_T;
            for t in 0..copy_t {
                let vl = spec_l[f * fl + t];
                let vr = spec_r[f * fr + t];
                inp[row0 + t] = vl.re;
                inp[row1 + t] = vl.im;
                inp[row2 + t] = vr.re;
                inp[row3 + t] = vr.im;
            }
        }

        let input_tensor = Tensor::from_array(([1usize, 4, DIM_F, DIM_T], inp))?;
        let outputs = sess.run(ort::inputs![input_tensor])?;
        let (_shape, pred) = outputs[0].try_extract_tensor::<f32>()?;

        let mut out_sl = vec![Complex::new(0.0_f32, 0.0_f32); n_bins_full * DIM_T];
        let mut out_sr = vec![Complex::new(0.0_f32, 0.0_f32); n_bins_full * DIM_T];
        for f in 0..DIM_F {
            let row0 = f * DIM_T;
            let row1 = (DIM_F + f) * DIM_T;
            let row2 = (2 * DIM_F + f) * DIM_T;
            let row3 = (3 * DIM_F + f) * DIM_T;
            let dst = f * DIM_T;
            for t in 0..DIM_T {
                out_sl[dst + t] = Complex::new(pred[row0 + t], pred[row1 + t]);
                out_sr[dst + t] = Complex::new(pred[row2 + t], pred[row3 + t]);
            }
        }

        let est_l = istft_1d(&out_sl, n_bins_full, DIM_T, N_FFT, HOP, CHUNK_LEN);
        let est_r = istft_1d(&out_sr, n_bins_full, DIM_T, N_FFT, HOP, CHUNK_LEN);

        for i in 0..CHUNK_LEN {
            let mut w = cw[i];
            if ci == 0 && i < fade {
                w = 1.0;
            }
            if ci + 1 == total_chunks && i + fade >= CHUNK_LEN {
                w = 1.0;
            }
            acc_l[st + i] += est_l[i] * w;
            acc_r[st + i] += est_r[i] * w;
            wacc[st + i] += w;
        }
    }

    let mut voc_l44 = Vec::with_capacity(n44);
    let mut voc_r44 = Vec::with_capacity(n44);
    for i in 0..n44 {
        let w = wacc[i].max(1e-8);
        voc_l44.push(acc_l[i] / w);
        voc_r44.push(acc_r[i] / w);
    }

    let (mut out_l, mut out_r) = resample_stereo(&voc_l44, &voc_r44, MODEL_SR, sr);
    out_l.truncate(orig_len);
    out_r.truncate(orig_len);
    for s in out_l.iter_mut().chain(out_r.iter_mut()) {
        *s /= scale;
    }

    let pk = out_l
        .iter()
        .chain(out_r.iter())
        .map(|s| s.abs())
        .fold(0.0_f32, f32::max);
    let gain = if pk > 0.98 { 0.95 / pk } else { 1.0 };

    let stem = src_path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let dst = unique_vocal_dst(packs_dir, &stem);
    let tmp = dst.with_extension("tmp.wav");
    fs::create_dir_all(packs_dir)?;
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&tmp, spec)?;
    for i in 0..out_l.len().min(out_r.len()) {
        writer.write_sample(((out_l[i] * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16)?;
        writer.write_sample(((out_r[i] * gain).clamp(-1.0, 1.0) * 32767.0).round() as i16)?;
    }
    writer.finalize()?;
    fs::rename(&tmp, &dst)?;
    progress(1.0, "纯人声提取完成".into());
    Ok(dst)
}
