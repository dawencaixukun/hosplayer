//! Windows WASAPI 系统声音内录（Loopback Capture）。
//! 直接录制系统正在播放到真实扬声器/耳机上的声音，完全不经过麦克风、不受环境噪音和外放影响。
use crate::devices;
use chrono::Local;
use parking_lot::Mutex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ,
};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

// SubFormat GUID data1 for IEEE float vs PCM inside WAVEFORMATEXTENSIBLE
const SUBFORMAT_DATA1_FLOAT: u32 = 0x0000_0003;

fn read_name(dev: &IMMDevice) -> String {
    use windows::core::GUID;
    const PKEY_FRIENDLY: windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY =
        windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY {
            fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
            pid: 14,
        };
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
            return String::new();
        };
        let Ok(pv) = store.GetValue(&PKEY_FRIENDLY) else {
            return String::new();
        };
        match PropVariantToStringAlloc(&pv) {
            Ok(pw) => {
                let s = pw.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pw.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

/// 选择用于系统内录的真实输出设备（优先系统默认输出，明确跳过 CABLE Input）。
fn find_loopback_render_device() -> anyhow::Result<(IMMDevice, String)> {
    devices::ensure_com();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| anyhow::anyhow!("创建设备枚举器失败: {e}"))?;

        if let Ok(def) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
            let name = read_name(&def);
            let low = name.to_lowercase();
            if !low.contains("cable input") && !low.contains("vb-audio") {
                return Ok((def, name));
            }
        }

        let coll = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| anyhow::anyhow!("枚举输出设备失败: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let name = read_name(&dev);
            let low = name.to_lowercase();
            if !low.contains("cable input") && !low.contains("vb-audio") {
                return Ok((dev, name));
            }
        }
        anyhow::bail!("找不到可用的真实扬声器/耳机输出设备")
    }
}

fn unique_rec_path(packs_dir: &Path) -> PathBuf {
    let ts = Local::now().format("%H%M%S");
    let mut dst = packs_dir.join(format!("内录_{ts}.wav"));
    let mut n = 2usize;
    while dst.exists() {
        dst = packs_dir.join(format!("内录_{ts}_{n}.wav"));
        n += 1;
    }
    dst
}

fn write_stereo_wav(path: &Path, stereo: &[f32], sr: u32) -> anyhow::Result<()> {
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
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        writer.write_sample(v)?;
    }
    writer.finalize()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

unsafe fn detect_is_float(fmt_ptr: *const WAVEFORMATEX) -> bool {
    let tag = (*fmt_ptr).wFormatTag;
    if tag == WAVE_FORMAT_IEEE_FLOAT {
        return true;
    }
    if tag == WAVE_FORMAT_PCM {
        return false;
    }
    if tag == WAVE_FORMAT_EXTENSIBLE && (*fmt_ptr).cbSize >= 22 {
        let base = fmt_ptr as *const u8;
        // SubFormat GUID Data1 is at byte offset 24 (after WAVEFORMATEX 18 + Samples 2 + ChannelMask 4)
        let d1_ptr = base.add(24) as *const u32;
        let data1 = d1_ptr.read_unaligned();
        return data1 == SUBFORMAT_DATA1_FLOAT;
    }
    (*fmt_ptr).wBitsPerSample == 32
}

pub struct LoopbackRecorder {
    stop_flag: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    started_at: Instant,
    device_name: String,
    buffer: Arc<Mutex<(Vec<f32>, u32)>>, // (interleaved stereo, samplerate)
    join: Option<JoinHandle<()>>,
}

impl LoopbackRecorder {
    pub fn start() -> anyhow::Result<Self> {
        let (_dev, dev_name) = find_loopback_render_device()?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let level_bits = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
        let buffer = Arc::new(Mutex::new((Vec::new(), 48000u32)));

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        let sf = stop_flag.clone();
        let lv = level_bits.clone();
        let buf_arc = buffer.clone();

        let join = thread::Builder::new()
            .name("vp-loopback".into())
            .spawn(move || unsafe {
                devices::ensure_com();
                let res = (|| -> anyhow::Result<(IAudioClient, IAudioCaptureClient, u32, usize, u16, bool)> {
                    let (dev, _) = find_loopback_render_device()?;
                    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
                    let mix_ptr = client.GetMixFormat()?;
                    if mix_ptr.is_null() {
                        anyhow::bail!("无法读取输出设备混音格式");
                    }
                    let sr = (*mix_ptr).nSamplesPerSec;
                    let ch = (*mix_ptr).nChannels.max(1) as usize;
                    let bits = (*mix_ptr).wBitsPerSample;
                    let is_float = detect_is_float(mix_ptr);
                    // 1 秒共享模式环回缓冲 (单位: 100ns)
                    let hns_buf = 10_000_000i64;
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        hns_buf,
                        0,
                        mix_ptr,
                        None,
                    )?;
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    let cap: IAudioCaptureClient = client.GetService()?;
                    client.Start()?;
                    Ok((client, cap, sr, ch, bits, is_float))
                })();

                let (client, cap, sr, ch, bits, is_float) = match res {
                    Ok(v) => {
                        buf_arc.lock().1 = v.2;
                        let _ = ready_tx.send(Ok(v.2));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };

                let bytes_per_sample = (bits / 8).max(1) as usize;
                let frame_bytes = ch * bytes_per_sample;
                // 上限 5 分钟，避免忘记关闭导致内存暴涨
                let max_frames = (sr as usize) * 300;
                let mut local: Vec<f32> = Vec::with_capacity((sr as usize) * 2 * 10);

                while !sf.load(Ordering::Relaxed) {
                    let Ok(mut packet_len) = cap.GetNextPacketSize() else {
                        break;
                    };
                    if packet_len == 0 {
                        // 无音频帧时平滑回落电平指示
                        let cur = f32::from_bits(lv.load(Ordering::Relaxed));
                        lv.store((cur * 0.78).to_bits(), Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(12));
                        continue;
                    }
                    while packet_len > 0 && !sf.load(Ordering::Relaxed) {
                        let mut data_ptr: *mut u8 = std::ptr::null_mut();
                        let mut num_frames = 0u32;
                        let mut flags = 0u32;
                        if cap
                            .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                            .is_err()
                        {
                            break;
                        }
                        let nf = num_frames as usize;
                        let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
                        let mut pk = 0.0_f32;
                        if silent {
                            local.resize(local.len() + nf * 2, 0.0);
                        } else {
                            let bytes = std::slice::from_raw_parts(data_ptr, nf * frame_bytes);
                            for f in 0..nf {
                                let base = f * frame_bytes;
                                let read_s = |c_idx: usize| -> f32 {
                                    let off = base + c_idx * bytes_per_sample;
                                    if is_float && bytes_per_sample == 4 {
                                        f32::from_le_bytes([
                                            bytes[off],
                                            bytes[off + 1],
                                            bytes[off + 2],
                                            bytes[off + 3],
                                        ])
                                    } else if !is_float && bytes_per_sample == 2 {
                                        i16::from_le_bytes([bytes[off], bytes[off + 1]]) as f32 / 32768.0
                                    } else if !is_float && bytes_per_sample == 3 {
                                        let v = ((bytes[off + 2] as i8 as i32) << 16)
                                            | ((bytes[off + 1] as i32) << 8)
                                            | (bytes[off] as i32);
                                        v as f32 / 8388608.0
                                    } else if !is_float && bytes_per_sample == 4 {
                                        i32::from_le_bytes([
                                            bytes[off],
                                            bytes[off + 1],
                                            bytes[off + 2],
                                            bytes[off + 3],
                                        ]) as f32
                                            / 2147483648.0
                                    } else {
                                        0.0
                                    }
                                };
                                let l = read_s(0);
                                let r = if ch >= 2 { read_s(1) } else { l };
                                pk = pk.max(l.abs()).max(r.abs());
                                local.push(l);
                                local.push(r);
                            }
                        }
                        let _ = cap.ReleaseBuffer(num_frames);
                        let prev = f32::from_bits(lv.load(Ordering::Relaxed));
                        let smoothed = if pk > prev { pk } else { prev * 0.8 + pk * 0.2 };
                        lv.store(smoothed.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
                        if local.len() / 2 >= max_frames {
                            sf.store(true, Ordering::Relaxed);
                            break;
                        }
                        packet_len = cap.GetNextPacketSize().unwrap_or(0);
                    }
                }

                let _ = client.Stop();
                let mut g = buf_arc.lock();
                g.0 = local;
                g.1 = sr;
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(_sr)) => Ok(Self {
                stop_flag,
                level_bits,
                started_at: Instant::now(),
                device_name: dev_name,
                buffer,
                join: Some(join),
            }),
            Ok(Err(e)) => anyhow::bail!(e),
            Err(_) => anyhow::bail!("启动系统内录超时"),
        }
    }

    pub fn elapsed_s(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.level_bits.load(Ordering::Relaxed))
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn cancel(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    pub fn stop_and_save(mut self, packs_dir: &Path) -> anyhow::Result<(PathBuf, f64)> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let (stereo, sr) = {
            let g = self.buffer.lock();
            (g.0.clone(), g.1)
        };
        let frames = stereo.len() / 2;
        let dur = frames as f64 / sr.max(1) as f64;
        if dur < 0.2 {
            anyhow::bail!("录制时间太短或未录到声音（至少 0.2 秒）");
        }
        let dst = unique_rec_path(packs_dir);
        write_stereo_wav(&dst, &stereo, sr)?;
        Ok((dst, dur))
    }
}
