//! Tauri 2 应用核心状态、命令、0.4s 设备监控与自动恢复、热键分发与安全退出。
pub mod config;
pub mod dereverb;
pub mod devices;
pub mod engine;
pub mod hotkeys;
pub mod notify;
pub mod modeldl;
pub mod packs;
pub mod recorder;

use crate::config::{AppConfig, HotkeysConfig};
use crate::engine::{AudioEngine, PlayStats};
use crate::hotkeys::HotkeyManager;
use crate::packs::{Pack, PackDto};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, WindowEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotDto {
    pub mode_on: bool,
    pub mic_name: String,
    pub mic_is_cable: bool,
    pub cable_ready: bool,
    pub stream_ok: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub playing: bool,
    pub playing_pack: Option<String>,
    pub playing_dur_s: Option<f64>,
    pub previewing: bool,
    pub preview_kind: Option<String>,
    pub preview_pack: Option<String>,
    pub preview_dur_s: Option<f64>,
    pub transitioning: bool,
    pub pack_idx: usize,
    /// 侧栏当前所在目录（相对 packs 根，正斜杠；空串 = 根目录）。
    pub cur_dir: String,
    /// 当前目录下的子文件夹（自然序，带包数）。
    pub dirs: Vec<packs::DirEntryDto>,
    pub packs: Vec<PackDto>,
    pub last_play: Option<PlayStats>,
    pub hotkeys: HotkeysConfig,
    pub target_rms_dbfs: f64,
    pub peak_ceiling_dbfs: f64,
    pub loudness_preset: Option<String>,
    /// 后台正在按新响度档位重适配语音包（前端显示「正在应用档位…」）。
    pub applying_packs: bool,
    /// 配置来源是否可信：config.json 带 hosplayer 版本标记才为 true；
    /// 被外部/旧版工具改写（标记缺失）为 false → 前端 0ms 标红。
    pub config_source_ok: bool,
    pub min_pack_seconds: f64,
    pub pre_roll_ms: f64,
    pub post_roll_ms: f64,
    pub wechat_adapt: bool,
    pub auto_fix_cable_format: bool,
    pub play_done_beep: bool,
    pub play_done_toast: bool,
    pub auto_return_real_mic: bool,
    pub monitor_during_play: bool,
    pub ai_device: String,
    pub recording: bool,
    pub record_device: Option<String>,
    pub data_root: String,
    pub load_errors: Vec<String>,
    /// 读不了的子目录（相对 packs 根的路径，根目录为空串）；侧栏据此显示红字+重试。
    pub dir_errors: Vec<String>,
    /// 通用模型外置下载契约：设置页模型区逐行读这组数据（含 ready/downloading/current_source/error）。
    pub models: Vec<modeldl::ModelDto>,
    /// 下载源列表：官方源置顶（不可删）+ 自定义备源。
    pub model_sources: Vec<modeldl::SourceDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaveformDto {
    pub pack_idx: usize,
    pub name: String,
    pub duration_s: f64,
    pub peaks: Vec<f32>,
}

pub struct RuntimeState {
    pub data_root: PathBuf,
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    pub backup_path: PathBuf,
    pub cfg: AppConfig,
    pub packs: Vec<Pack>,
    pub load_errors: Vec<String>,
    pub dir_errors: Vec<String>,
    pub pack_idx: usize,
    pub cur_dir: String,
    pub applying_packs: bool,
    pub mode_on: bool,
    pub error: Option<String>,
    pub recover_until: Option<Instant>,
    pub format_notice: Option<String>,
    pub cable_mic: Option<devices::Endpoint>,
    pub cable_spk: Option<devices::Endpoint>,
    pub real_mic: Option<devices::Endpoint>,
    pub mic_name: String,
    pub mic_is_cable: bool,
    pub stream_ok: bool,
    pub engine_error: Option<String>,
    pub engine: Option<AudioEngine>,
    pub preview: Option<AudioEngine>,
    pub preview_kind: Option<String>,
    pub preview_pack: Option<String>,
    pub preview_dur_s: Option<f64>,
    pub transitioning: bool,
    pub last_play: Option<PlayStats>,
    pub playing_pack: Option<String>,
    pub playing_dur_s: Option<f64>,
    pub play_gen: u64,
    pub model_downloading: std::collections::HashSet<String>,
    pub model_current_source: std::collections::BTreeMap<String, String>,
    pub model_errors: std::collections::BTreeMap<String, String>,
    pub recorder: Option<recorder::LoopbackRecorder>,
    pub record_ticker_stop: Option<Arc<AtomicBool>>,
    pub hotkeys_mgr: Option<HotkeyManager>,
}

pub struct SharedApp {
    pub inner: Mutex<RuntimeState>,
    pub device_lock: Mutex<()>,
    pub stop_flag: AtomicBool,
    pub app_handle: Mutex<Option<AppHandle>>,
    /// 重载串行化：同一时刻只有一次 load_library 在跑，避免并发写适配缓存。
    pub reload_lock: Mutex<()>,
    /// 重载代次：切档位很快时旧的算完直接作废，只应用最新一次。
    pub reload_gen: AtomicU64,
}

impl SharedApp {
    fn packs_dir(&self, cfg: &AppConfig, root: &PathBuf) -> PathBuf {
        let p = PathBuf::from(&cfg.packs_dir);
        if p.is_absolute() { p } else { root.join(p) }
    }

    fn adapt_dir(&self, cfg: &AppConfig, root: &PathBuf) -> PathBuf {
        let p = PathBuf::from(&cfg.adapt_dir);
        if p.is_absolute() { p } else { root.join(p) }
    }

    pub fn snapshot(&self) -> SnapshotDto {
        let g = self.inner.lock();
        let playing = g.engine.as_ref().map(|e| e.is_playing()).unwrap_or(false);
        let previewing = g.preview.as_ref().map(|e| e.is_playing()).unwrap_or(false);
        let cur_pack = g.packs.get(g.pack_idx);
        let mut notice = g.format_notice.clone();
        if notice.is_none() && g.packs.is_empty() {
            notice = Some("packs/ 目录里没有可用的 WAV 语音包，可点左侧「+ 导入语音包」添加".into());
        }
        if notice.is_none() {
            if let Some(p) = cur_pack {
                if p.short {
                    notice = Some(format!(
                        "「{}」仅 {:.2}s（<{:.1}s），微信可能提示说话时间太短",
                        p.name, p.duration_s, g.cfg.min_pack_seconds
                    ));
                }
            }
        }
        if notice.is_none() && !g.mode_on && g.mic_is_cable && g.error.is_none() {
            notice = Some(format!(
                "默认输入仍是 CABLE Output：按 {} 进入语音包模式，或切回真麦",
                g.cfg.hotkeys.toggle_mode.to_uppercase()
            ));
        }
        if notice.is_none() {
            if let Some(lp) = &g.last_play {
                if lp.underflows > 0 {
                    notice = Some("上次播放检测到音频欠载，可能出现轻微卡顿".into());
                }
            }
        }

        SnapshotDto {
            mode_on: g.mode_on,
            mic_name: g.mic_name.clone(),
            mic_is_cable: g.mic_is_cable,
            cable_ready: g.cable_mic.is_some() && g.cable_spk.is_some(),
            stream_ok: g.stream_ok,
            error: g.error.clone(),
            notice,
            playing,
            playing_pack: if playing { g.playing_pack.clone() } else { None },
            playing_dur_s: if playing { g.playing_dur_s } else { None },
            previewing,
            preview_kind: if previewing { g.preview_kind.clone() } else { None },
            preview_pack: if previewing { g.preview_pack.clone() } else { None },
            preview_dur_s: if previewing { g.preview_dur_s } else { None },
            transitioning: g.transitioning,
            pack_idx: g.pack_idx,
            cur_dir: g.cur_dir.clone(),
            dirs: packs::list_dirs(&self.packs_dir(&g.cfg, &g.data_root), &g.cur_dir),
            packs: g.packs.iter().enumerate().map(|(i, p)| p.to_dto(i)).collect(),
            last_play: g.last_play.clone(),
            hotkeys: g.cfg.hotkeys.clone(),
            target_rms_dbfs: g.cfg.target_rms_dbfs,
            peak_ceiling_dbfs: g.cfg.peak_ceiling_dbfs,
            loudness_preset: g.cfg.loudness_preset.clone(),
            applying_packs: g.applying_packs,
            config_source_ok: config::config_source_ok(&g.config_path),
            models: modeldl::build_models_snapshot(&g.data_root, &g.model_downloading, &g.model_current_source, &g.model_errors),
            model_sources: modeldl::list_sources(&g.data_root),
            min_pack_seconds: g.cfg.min_pack_seconds,
            pre_roll_ms: g.cfg.pre_roll_ms,
            post_roll_ms: g.cfg.post_roll_ms,
            wechat_adapt: g.cfg.wechat_adapt,
            auto_fix_cable_format: g.cfg.auto_fix_cable_format,
            play_done_beep: g.cfg.play_done_beep,
            play_done_toast: g.cfg.play_done_toast,
            auto_return_real_mic: g.cfg.auto_return_real_mic,
            monitor_during_play: g.cfg.monitor_during_play,
            ai_device: g.cfg.ai_device.clone(),
            recording: g.recorder.is_some(),
            record_device: g.recorder.as_ref().map(|r| r.device_name().to_string()),
            data_root: g.data_root.display().to_string(),
            load_errors: g.load_errors.clone(),
            dir_errors: g.dir_errors.clone(),
        }
    }

    pub fn emit_state(&self) {
        let snap = self.snapshot();
        if let Some(h) = self.app_handle.lock().as_ref() {
            let _ = h.emit("state-changed", &snap);
        }
    }

    /// 同步重载（其余调用方保持原语义）：并发时串行化，只应用最新一次的结果。
    pub fn reload_packs(&self, preserve_name: Option<String>) {
        let gen = self.reload_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.apply_reload(preserve_name, gen);
    }

    /// 当前配置对应的适配档位是否整库命中缓存（仅 stat，秒判）。
    fn adapt_cache_ready_for_cfg(&self) -> bool {
        let (pdir, adir, cfg) = {
            let g = self.inner.lock();
            if !g.cfg.wechat_adapt || g.cfg.loudness_preset.as_deref() == Some("native") {
                return false;
            }
            (
                self.packs_dir(&g.cfg, &g.data_root),
                self.adapt_dir(&g.cfg, &g.data_root),
                g.cfg.clone(),
            )
        };
        packs::adapt_cache_ready(
            &pdir,
            &adir,
            cfg.cable_rate,
            cfg.target_rms_dbfs,
            cfg.peak_ceiling_dbfs,
            cfg.adapt_lowpass_hz,
            cfg.adapt_highpass_hz,
            cfg.adapt_transition_hz,
        )
    }

    /// 后台重载：立即返回，UI 先拿到新档位配置；适配在后台线程做完再推一次状态。
    pub fn reload_packs_async(self: &Arc<Self>, preserve_name: Option<String>) {
        let gen = self.reload_gen.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut g = self.inner.lock();
            g.applying_packs = true;
        }
        self.emit_state();
        let me = self.clone();
        thread::spawn(move || {
            me.apply_reload(preserve_name, gen);
        });
    }

    fn apply_reload(&self, preserve_name: Option<String>, gen: u64) {
        let _guard = self.reload_lock.lock();
        // 排队期间又有更新的重载请求：交给它做，这次直接作废
        if gen != self.reload_gen.load(Ordering::SeqCst) {
            return;
        }
        let (pdir, adir, cfg, old_name) = {
            let g = self.inner.lock();
            let old = preserve_name.or_else(|| g.packs.get(g.pack_idx).map(|p| p.name.clone()));
            (
                self.packs_dir(&g.cfg, &g.data_root),
                self.adapt_dir(&g.cfg, &g.data_root),
                g.cfg.clone(),
                old,
            )
        };
        let (lib, errs, dir_errs) = packs::load_library(
            &pdir,
            &adir,
            cfg.cable_rate,
            cfg.target_rms_dbfs,
            cfg.peak_ceiling_dbfs,
            cfg.min_pack_seconds,
            cfg.wechat_adapt && cfg.loudness_preset.as_deref() != Some("native"),
            cfg.loudness_preset.as_deref() == Some("native"),
            cfg.adapt_lowpass_hz,
            cfg.adapt_highpass_hz,
            cfg.adapt_transition_hz,
        );
        // 算完发现已被更新的请求取代：丢弃这次结果（新请求会把 applying_packs 收尾）
        if gen != self.reload_gen.load(Ordering::SeqCst) {
            return;
        }
        let mut idx = 0;
        if let Some(target) = old_name {
            if let Some(pos) = lib.iter().position(|p| p.name == target) {
                idx = pos;
            }
        }
        let mut fell_back = false;
        {
            let mut g = self.inner.lock();
            g.packs = lib;
            g.load_errors = errs;
            g.dir_errors = dir_errs;
            g.pack_idx = idx;
            g.applying_packs = false;
            // 当前目录被外部删除/改名：回退到最近一个仍存在的上级（最差回根）
            if !g.cur_dir.is_empty() {
                let pdir = self.packs_dir(&g.cfg, &g.data_root);
                let (cur, fell) = packs::fallback_existing_dir(&pdir, &g.cur_dir);
                fell_back = fell;
                g.cur_dir = cur;
            }
        }
        if fell_back {
            if let Some(h) = self.app_handle.lock().as_ref() {
                let _ = h.emit("dir-fallback", &());
            }
        }
        self.emit_state();
    }

    fn ensure_cable_engine(self: &Arc<Self>) -> bool {
        let (already_ok, sr, pre, post) = {
            let g = self.inner.lock();
            (
                g.engine.as_ref().map(|e| e.is_open()).unwrap_or(false),
                g.cfg.cable_rate,
                g.cfg.pre_roll_ms,
                g.cfg.post_roll_ms,
            )
        };
        if already_ok {
            self.inner.lock().stream_ok = true;
            return true;
        }
        let me = self.clone();
        let on_fin = Arc::new(move |stats: PlayStats| {
            let (do_beep, do_toast, auto_return, my_gen, pack_name, dur_s) = {
                let mut g = me.inner.lock();
                g.last_play = Some(stats.clone());
                g.playing_pack = None;
                g.playing_dur_s = None;
                (
                    g.cfg.play_done_beep,
                    g.cfg.play_done_toast,
                    g.cfg.auto_return_real_mic,
                    g.play_gen,
                    stats.pack.clone(),
                    stats.dur,
                )
            };
            let me2 = me.clone();
            thread::spawn(move || {
                if let Some(h) = me2.app_handle.lock().as_ref() {
                    let _ = h.emit("play-finished", &stats);
                }
                me2.emit_state();
                if do_toast {
                    notify::show_done_toast(
                        "已播完，可以松开发送".into(),
                        format!("{pack_name} · {dur_s:.2}s"),
                    );
                }
                if do_beep {
                    me2.play_done_chime();
                }
                if auto_return {
                    // 留 1.2s 给用户松开微信发送键；期间若重新播放则取消本次自动切回
                    thread::sleep(Duration::from_millis(1200));
                    let should_exit = {
                        let g = me2.inner.lock();
                        let still_playing = g.engine.as_ref().map(|e| e.is_playing()).unwrap_or(false);
                        g.cfg.auto_return_real_mic && g.mode_on && !still_playing && g.play_gen == my_gen
                    };
                    if should_exit {
                        me2.exit_pack_mode();
                    }
                }
            });
        });
        match AudioEngine::open_cable(sr, pre, post, on_fin) {
            Ok(eng) => {
                let mut g = self.inner.lock();
                g.engine = Some(eng);
                g.stream_ok = true;
                g.engine_error = None;
                true
            }
            Err(e) => {
                let mut g = self.inner.lock();
                g.stream_ok = false;
                g.engine_error = Some(e.to_string());
                false
            }
        }
    }

    fn ensure_preview_engine(self: &Arc<Self>) -> Result<(), String> {
        let cur_default = engine::current_default_speaker_name();
        let (ok, sr, same_dev) = {
            let g = self.inner.lock();
            let open = g.preview.as_ref().map(|e| e.is_open()).unwrap_or(false);
            let cur_name = g.preview.as_ref().map(|e| e.device_name.clone());
            let same = match (&cur_default, &cur_name) {
                (Some(d), Some(c)) => d == c,
                _ => open,
            };
            (open, g.cfg.cable_rate, same)
        };
        if ok && same_dev {
            return Ok(());
        }
        // 系统默认播放设备已变化（如任务栏从扬声器切到耳机），自动重建试听/耳返流
        if ok && !same_dev {
            if let Some(old) = self.inner.lock().preview.take() {
                old.stop();
                drop(old);
            }
        }
        let me = self.clone();
        let on_fin = Arc::new(move |_stats: PlayStats| {
            {
                let mut g = me.inner.lock();
                g.preview_kind = None;
                g.preview_pack = None;
                g.preview_dur_s = None;
            }
            let me2 = me.clone();
            thread::spawn(move || me2.emit_state());
        });
        match AudioEngine::open_speaker_preview(sr, on_fin) {
            Ok(eng) => {
                self.inner.lock().preview = Some(eng);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn play_done_chime(self: &Arc<Self>) {
        if self.ensure_preview_engine().is_err() {
            return;
        }
        let mut g = self.inner.lock();
        if let Some(pv) = g.preview.as_mut() {
            // 正在试听时不打断
            if pv.is_playing() {
                return;
            }
            pv.pre_roll_ms = 0.0;
            pv.post_roll_ms = 0.0;
            let sr = pv.samplerate;
            let chime = engine::make_done_chime_stereo(sr);
            let _ = pv.play("__chime__".into(), 0.14, &chime);
        }
    }

    pub fn stop_preview(&self) {
        let mut g = self.inner.lock();
        if let Some(pv) = g.preview.as_ref() {
            pv.stop();
        }
        g.preview_kind = None;
        g.preview_pack = None;
        g.preview_dur_s = None;
    }

    pub fn seek_playback(&self, ratio: f64) {
        let r = ratio.clamp(0.0, 0.995);
        let g = self.inner.lock();
        if let Some(e) = g.engine.as_ref() {
            if e.is_playing() {
                e.seek(r);
            }
        }
        if matches!(g.preview_kind.as_deref(), Some("monitor") | Some("full") | Some("slice")) {
            if let Some(pv) = g.preview.as_ref() {
                if pv.is_playing() {
                    pv.seek(r);
                }
            }
        }
    }

    /// 拖动进度条时先暂停声音：主播放与扬声器试听一起静音并停住位置。
    pub fn set_playback_paused(&self, paused: bool) {
        let g = self.inner.lock();
        if let Some(e) = g.engine.as_ref() {
            e.set_paused(paused);
        }
        if matches!(g.preview_kind.as_deref(), Some("monitor") | Some("full") | Some("slice")) {
            if let Some(pv) = g.preview.as_ref() {
                pv.set_paused(paused);
            }
        }
    }

    pub fn play_from_ratio(self: &Arc<Self>, ratio: f64) {
        let is_playing = self
            .inner
            .lock()
            .engine
            .as_ref()
            .map(|e| e.is_playing())
            .unwrap_or(false);
        if is_playing {
            self.seek_playback(ratio);
            return;
        }
        let r = ratio.clamp(0.0, 0.995);
        let me = self.clone();
        self.stop_preview();
        let (need_switch, has_packs) = {
            let g = self.inner.lock();
            (!g.mode_on || !g.mic_is_cable || !g.stream_ok || g.engine.is_none(), !g.packs.is_empty())
        };
        if !has_packs {
            return;
        }
        if need_switch {
            thread::spawn(move || {
                me.enter_pack_mode();
                let ready = {
                    let g = me.inner.lock();
                    g.mode_on && g.mic_is_cable && g.stream_ok && g.engine.is_some()
                };
                if !ready {
                    return;
                }
                thread::sleep(Duration::from_millis(80));
                me.play_ready_now_at(r);
            });
            return;
        }
        self.play_ready_now_at(r);
    }

    pub fn stop_playback(self: &Arc<Self>) {
        {
            let mut g = self.inner.lock();
            if let Some(e) = g.engine.as_ref() {
                e.stop();
            }
            if let Some(pv) = g.preview.as_ref() {
                pv.stop();
            }
            g.preview_kind = None;
            g.preview_pack = None;
            g.preview_dur_s = None;
            g.play_gen = g.play_gen.wrapping_add(1);
            g.playing_pack = None;
            g.playing_dur_s = None;
        }
        let me = self.clone();
        thread::spawn(move || {
            if let Some(h) = me.app_handle.lock().as_ref() {
                let _ = h.emit("play-stopped", &());
            }
            me.emit_state();
        });
    }

    pub fn play_current(self: &Arc<Self>) {
        // 正在播放时再按 F8 / 点按钮 → 立即停止（同时停掉耳返），不再重头听到尾
        let already_playing = self
            .inner
            .lock()
            .engine
            .as_ref()
            .map(|e| e.is_playing())
            .unwrap_or(false);
        if already_playing {
            self.stop_playback();
            return;
        }

        // 先停止本地试听，避免双路同时出声
        self.stop_preview();

        // 若当前在真麦模式，一键直发：自动切到 CABLE Output 后直接播（无需手动先点「进入语音包」）
        let (need_switch, has_packs) = {
            let g = self.inner.lock();
            (!g.mode_on || !g.mic_is_cable || !g.stream_ok || g.engine.is_none(), !g.packs.is_empty())
        };
        if !has_packs {
            self.inner.lock().error = Some("没有可用的语音包（packs/ 目录为空）".into());
            let me = self.clone();
            thread::spawn(move || me.emit_state());
            return;
        }
        if need_switch {
            let me = self.clone();
            thread::spawn(move || {
                me.enter_pack_mode();
                let ready = {
                    let g = me.inner.lock();
                    g.mode_on && g.mic_is_cable && g.stream_ok && g.engine.is_some()
                };
                if !ready {
                    return;
                }
                // 留极短缓冲让 Windows 音频栈传播默认设备变更
                thread::sleep(Duration::from_millis(80));
                me.play_ready_now();
            });
            return;
        }
        self.play_ready_now();
    }

    fn play_ready_now(self: &Arc<Self>) {
        self.play_ready_now_at(0.0);
    }

    fn play_ready_now_at(self: &Arc<Self>, start_ratio: f64) {
        let r = start_ratio.clamp(0.0, 0.995);
        let (pack_opt, want_monitor, pre_ms, post_ms) = {
            let mut g = self.inner.lock();
            if !g.mode_on || !g.mic_is_cable || !g.stream_ok || g.engine.is_none() || g.packs.is_empty() {
                return;
            }
            let pack = g.packs[g.pack_idx].clone();
            let eng = g.engine.as_ref().unwrap();
            let res = eng.play(pack.name.clone(), pack.duration_s, &pack.samples);
            match res {
                Ok(_) => {
                    if r > 0.001 {
                        eng.seek(r);
                    }
                    g.play_gen = g.play_gen.wrapping_add(1);
                    let total_dur = pack.duration_s + (g.cfg.pre_roll_ms + g.cfg.post_roll_ms) / 1000.0;
                    g.playing_pack = Some(pack.name.clone());
                    g.playing_dur_s = Some(total_dur);
                    if let Some(e) = g.error.as_deref() {
                        if !e.contains("未检测到 VB-Cable") {
                            g.error = None;
                        }
                    }
                    (Some(pack), g.cfg.monitor_during_play, g.cfg.pre_roll_ms, g.cfg.post_roll_ms)
                }
                Err(e) => {
                    g.error = Some(format!("播放失败：{e}"));
                    (None, false, 0.0, 0.0)
                }
            }
        };

        // 同步耳返：仅把同一条语音包推进扬声器/耳机（绝不采集真麦，零啸叫）
        if let (Some(pack), true) = (pack_opt, want_monitor) {
            let me_mon = self.clone();
            thread::spawn(move || {
                if me_mon.ensure_preview_engine().is_ok() {
                    let mut g = me_mon.inner.lock();
                    if let Some(pv) = g.preview.as_mut() {
                        pv.pre_roll_ms = pre_ms;
                        pv.post_roll_ms = post_ms;
                        pv.stop();
                        if pv.play(pack.name, pack.duration_s, &pack.samples).is_ok() {
                            if r > 0.001 {
                                pv.seek(r);
                            }
                            g.preview_kind = Some("monitor".into());
                        }
                    }
                }
            });
        }

        let me = self.clone();
        thread::spawn(move || {
            if r > 0.001 {
                if let Some(h) = me.app_handle.lock().as_ref() {
                    let _ = h.emit("play-seeked", &serde_json::json!({ "ratio": r }));
                }
            }
            me.emit_state();
        });
    }

    pub fn toggle_preview(self: &Arc<Self>) {
        let (is_playing, kind) = {
            let g = self.inner.lock();
            (
                g.preview.as_ref().map(|e| e.is_playing()).unwrap_or(false),
                g.preview_kind.clone(),
            )
        };
        if is_playing && kind.as_deref() != Some("slice") && kind.as_deref() != Some("monitor") {
            self.stop_preview();
            self.emit_state();
            return;
        }
        // 若正在走虚拟麦播放，先停掉发送流，避免两首歌同时出声或进度条串歌
        let stopped_send = {
            let mut g = self.inner.lock();
            let was = g.engine.as_ref().map(|e| e.is_playing()).unwrap_or(false);
            if let Some(e) = g.engine.as_ref() {
                if was {
                    e.stop();
                }
            }
            if was {
                g.play_gen = g.play_gen.wrapping_add(1);
                g.playing_pack = None;
                g.playing_dur_s = None;
            }
            was
        };
        if stopped_send {
            if let Some(h) = self.app_handle.lock().as_ref() {
                let _ = h.emit("play-stopped", &());
            }
        }
        if let Err(e) = self.ensure_preview_engine() {
            self.inner.lock().error = Some(format!("本地试听失败：{e}"));
            self.emit_state();
            return;
        }
        let mut g = self.inner.lock();
        let Some(pack) = g.packs.get(g.pack_idx).cloned() else {
            g.error = Some("没有可试听的语音包".into());
            drop(g);
            self.emit_state();
            return;
        };
        if let Some(pv) = g.preview.as_mut() {
            pv.pre_roll_ms = 0.0;
            pv.post_roll_ms = 0.0;
            pv.stop();
            match pv.play(pack.name.clone(), pack.duration_s, &pack.samples) {
                Ok(_) => {
                    g.preview_kind = Some("full".into());
                    g.preview_pack = Some(pack.name);
                    g.preview_dur_s = Some(pack.duration_s);
                    if g.error.as_deref().map(|e| e.starts_with("本地试听失败") || e.starts_with("没有可试听")).unwrap_or(false) {
                        g.error = None;
                    }
                }
                Err(e) => {
                    g.preview_kind = None;
                    g.preview_pack = None;
                    g.preview_dur_s = None;
                    g.error = Some(format!("本地试听失败：{e}"));
                }
            }
        }
        drop(g);
        self.emit_state();
    }

    pub fn preview_slice(self: &Arc<Self>, start_s: f64, end_s: f64) -> Result<(), String> {
        let (is_playing, kind) = {
            let g = self.inner.lock();
            (
                g.preview.as_ref().map(|e| e.is_playing()).unwrap_or(false),
                g.preview_kind.clone(),
            )
        };
        if is_playing && kind.as_deref() == Some("slice") {
            self.stop_preview();
            self.emit_state();
            return Ok(());
        }
        self.ensure_preview_engine()?;
        let mut g = self.inner.lock();
        let pack = g
            .packs
            .get(g.pack_idx)
            .ok_or_else(|| "没有选中的语音包".to_string())?;
        let seg = packs::slice_stereo_samples(&pack.samples, pack.samplerate, start_s, end_s);
        if seg.is_empty() {
            return Err("选区为空".into());
        }
        let dur = (seg.len() / 2) as f64 / pack.samplerate as f64;
        let name = pack.name.clone();
        if let Some(pv) = g.preview.as_mut() {
            pv.pre_roll_ms = 0.0;
            pv.post_roll_ms = 0.0;
            pv.stop();
            pv.play(name.clone(), dur, &seg).map_err(|e| e.to_string())?;
            g.preview_kind = Some("slice".into());
            g.preview_pack = Some(name);
            g.preview_dur_s = Some(dur);
        }
        drop(g);
        self.emit_state();
        Ok(())
    }

    pub fn enter_pack_mode(self: &Arc<Self>) {
        let _dev_guard = self.device_lock.lock();
        {
            self.inner.lock().transitioning = true;
        }
        self.emit_state();

        let cable_mic = devices::find_cable_mic();
        let cable_spk = devices::find_cable_speaker();
        {
            let mut g = self.inner.lock();
            g.cable_mic = cable_mic.clone();
            g.cable_spk = cable_spk.clone();
        }
        let (Some(cm), Some(_cs)) = (cable_mic, cable_spk) else {
            let mut g = self.inner.lock();
            g.transitioning = false;
            g.error = Some(
                "未检测到 VB-Cable 虚拟声卡（CABLE Output / CABLE Input）。请先安装驱动并重启电脑".into(),
            );
            drop(g);
            self.emit_state();
            return;
        };

        let saved_id = {
            let g = self.inner.lock();
            g.real_mic
                .as_ref()
                .map(|m| m.id.clone())
                .or_else(|| config::load_state(&g.state_path).real_mic_id)
        };
        if let Some(real) = devices::find_real_mic(saved_id.as_deref()) {
            let st_path = self.inner.lock().state_path.clone();
            config::save_state(
                &st_path,
                &config::AppStatePersist {
                    real_mic_id: Some(real.id.clone()),
                },
            );
            self.inner.lock().real_mic = Some(real);
        }

        if !self.ensure_cable_engine() {
            let mut g = self.inner.lock();
            let e = g.engine_error.clone().unwrap_or_else(|| "未知错误".into());
            g.transitioning = false;
            g.error = Some(format!("CABLE Input 播放流打不开：{e}"));
            drop(g);
            self.emit_state();
            return;
        }
        if let Err(e) = devices::set_default_mic(&cm.id) {
            let mut g = self.inner.lock();
            g.transitioning = false;
            g.error = Some(format!("切换默认输入到 CABLE Output 失败：{e}"));
            drop(g);
            self.emit_state();
            return;
        }
        {
            let mut g = self.inner.lock();
            g.mode_on = true;
            g.transitioning = false;
            g.mic_name = cm.name;
            g.mic_is_cable = true;
            g.error = None;
            g.recover_until = None;
        }
        self.emit_state();
    }

    pub fn exit_pack_mode(&self) {
        let _dev_guard = self.device_lock.lock();
        {
            self.inner.lock().transitioning = true;
        }
        self.emit_state();

        self.stop_preview();
        if let Some(e) = self.inner.lock().engine.as_ref() {
            e.stop();
        }
        let pref = {
            let g = self.inner.lock();
            g.real_mic
                .as_ref()
                .map(|m| m.id.clone())
                .or_else(|| config::load_state(&g.state_path).real_mic_id)
        };
        let Some(real) = devices::find_real_mic(pref.as_deref()) else {
            let mut g = self.inner.lock();
            g.transitioning = false;
            g.error = Some("找不到真实麦克风，默认输入仍是 CABLE Output".into());
            drop(g);
            self.emit_state();
            return;
        };
        if let Err(e) = devices::set_default_mic(&real.id) {
            let mut g = self.inner.lock();
            g.transitioning = false;
            g.error = Some(format!("切回真实麦克风失败：{e}"));
            drop(g);
            self.emit_state();
            return;
        }
        {
            let mut g = self.inner.lock();
            g.mode_on = false;
            g.transitioning = false;
            g.mic_name = real.name.clone();
            g.mic_is_cable = false;
            g.real_mic = Some(real);
            g.error = None;
            g.playing_pack = None;
            g.recover_until = None;
        }
        self.emit_state();
    }

    pub fn toggle_mode(self: &Arc<Self>) {
        let on = self.inner.lock().mode_on;
        if on {
            self.exit_pack_mode();
        } else {
            self.enter_pack_mode();
        }
    }

    pub fn select_pack(&self, idx: usize) {
        let (changed, stopped) = {
            let mut g = self.inner.lock();
            if idx < g.packs.len() && idx != g.pack_idx {
                g.pack_idx = idx;
                let had_engine = g.engine.as_ref().map(|e| e.is_playing()).unwrap_or(false);
                let had_preview = g.preview.as_ref().map(|e| e.is_playing()).unwrap_or(false);
                if let Some(e) = g.engine.as_ref() {
                    e.stop();
                }
                if let Some(pv) = g.preview.as_ref() {
                    pv.stop();
                }
                g.play_gen = g.play_gen.wrapping_add(1);
                g.playing_pack = None;
                g.playing_dur_s = None;
                g.preview_kind = None;
                g.preview_pack = None;
                g.preview_dur_s = None;
                (true, had_engine || had_preview)
            } else {
                (false, false)
            }
        };
        if stopped {
            if let Some(h) = self.app_handle.lock().as_ref() {
                let _ = h.emit("play-stopped", &());
            }
        }
        if changed {
            self.emit_state();
        }
    }

    pub fn step_pack(&self, delta: isize) {
        let (changed, stopped) = {
            let mut g = self.inner.lock();
            // 只在当前目录内的语音包里循环切
            let scope: Vec<usize> = g
                .packs
                .iter()
                .enumerate()
                .filter(|(_, p)| p.rel_dir == g.cur_dir)
                .map(|(i, _)| i)
                .collect();
            if scope.is_empty() {
                (false, false)
            } else {
                let len = scope.len() as isize;
                let next = match scope.iter().position(|&i| i == g.pack_idx) {
                    Some(k) => scope[((k as isize + delta).rem_euclid(len)) as usize],
                    None => if delta < 0 { scope[(len - 1) as usize] } else { scope[0] },
                };
                if next != g.pack_idx {
                    g.pack_idx = next;
                    let had_engine = g.engine.as_ref().map(|e| e.is_playing()).unwrap_or(false);
                    let had_preview = g.preview.as_ref().map(|e| e.is_playing()).unwrap_or(false);
                    if let Some(e) = g.engine.as_ref() {
                        e.stop();
                    }
                    if let Some(pv) = g.preview.as_ref() {
                        pv.stop();
                    }
                    g.play_gen = g.play_gen.wrapping_add(1);
                    g.playing_pack = None;
                    g.playing_dur_s = None;
                    g.preview_kind = None;
                    g.preview_pack = None;
                    g.preview_dur_s = None;
                    (true, had_engine || had_preview)
                } else {
                    (false, false)
                }
            }
        };
        if stopped {
            if let Some(h) = self.app_handle.lock().as_ref() {
                let _ = h.emit("play-stopped", &());
            }
        }
        if changed {
            self.emit_state();
        }
    }

    pub fn restore_real_mic_on_exit(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.stop_preview();
        let (mode_on, pref) = {
            let mut g = self.inner.lock();
            if let Some(st) = g.record_ticker_stop.take() {
                st.store(true, Ordering::Relaxed);
            }
            if let Some(rec) = g.recorder.take() {
                rec.cancel();
            }
            if let Some(mut hk) = g.hotkeys_mgr.take() {
                hk.stop();
            }
            if let Some(e) = g.engine.as_ref() {
                e.stop();
            }
            let pref = g
                .real_mic
                .as_ref()
                .map(|m| m.id.clone())
                .or_else(|| config::load_state(&g.state_path).real_mic_id);
            (g.mode_on, pref)
        };
        if mode_on {
            if let Some(real) = devices::find_real_mic(pref.as_deref()) {
                let _ = devices::set_default_mic(&real.id);
            }
        }
    }

    fn handle_hotkey(self: &Arc<Self>, action: String) {
        // 绝不在 WH_KEYBOARD_LL 钩子线程里做阻塞 IPC 或 COM 调用
        if action == "play" {
            self.play_current();
            return;
        }
        let me = self.clone();
        thread::spawn(move || match action.as_str() {
            "preview" => me.toggle_preview(),
            "toggle_mode" => me.toggle_mode(),
            "record" => me.toggle_record_hotkey(),
            "quit" => {
                me.restore_real_mic_on_exit();
                if let Some(h) = me.app_handle.lock().as_ref() {
                    h.exit(0);
                }
            }
            "next_pack" => me.step_pack(1),
            "prev_pack" => me.step_pack(-1),
            s if s.starts_with("select_") => {
                if let Ok(n) = s["select_".len()..].parse::<usize>() {
                    if n >= 1 {
                        me.select_pack(n - 1);
                    }
                }
            }
            _ => {}
        });
    }

    pub fn toggle_record_hotkey(self: &Arc<Self>) {
        let is_rec = self.inner.lock().recorder.is_some();
        if is_rec {
            match self.stop_record_internal() {
                Ok((idx, stem, dur)) => {
                    if let Some(h) = self.app_handle.lock().as_ref() {
                        let _ = h.emit(
                            "record-saved",
                            &serde_json::json!({ "index": idx, "name": stem, "duration_s": dur }),
                        );
                    }
                }
                Err(e) => {
                    self.inner.lock().error = Some(e);
                    self.emit_state();
                }
            }
        } else {
            match self.start_record_internal() {
                Ok(dev) => {
                    if let Some(h) = self.app_handle.lock().as_ref() {
                        let _ = h.emit("record-started", &serde_json::json!({ "device": dev }));
                    }
                }
                Err(e) => {
                    self.inner.lock().error = Some(format!("启动内录失败：{e}"));
                    self.emit_state();
                }
            }
        }
    }

    pub fn start_record_internal(self: &Arc<Self>) -> Result<String, String> {
        if self.inner.lock().recorder.is_some() {
            return Err("正在内录中".into());
        }
        self.stop_preview();
        let rec = recorder::LoopbackRecorder::start().map_err(|e| e.to_string())?;
        let dev_name = rec.device_name().to_string();
        let hk_rec = {
            let mut g = self.inner.lock();
            g.recorder = Some(rec);
            let stop_tok = Arc::new(AtomicBool::new(false));
            g.record_ticker_stop = Some(stop_tok.clone());
            let hk = g.cfg.hotkeys.record.to_uppercase();
            (stop_tok, hk)
        };
        let (stop_tok, hk_label) = hk_rec;
        self.emit_state();
        notify::show_toast(
            "正在内录系统声音".into(),
            format!("再按 {hk_label} 或点击停止结束"),
            notify::ToastTone::Recording,
        );

        let me = self.clone();
        thread::Builder::new()
            .name("vp-rec-tick".into())
            .spawn(move || {
                while !stop_tok.load(Ordering::Relaxed) {
                    let payload = {
                        let g = me.inner.lock();
                        g.recorder.as_ref().map(|r| {
                            serde_json::json!({
                                "elapsed_s": r.elapsed_s(),
                                "level": r.level(),
                                "device": r.device_name(),
                            })
                        })
                    };
                    if let Some(p) = payload {
                        if let Some(h) = me.app_handle.lock().as_ref() {
                            let _ = h.emit("record-tick", &p);
                        }
                    } else {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            })
            .ok();
        Ok(dev_name)
    }

    pub fn stop_record_internal(&self) -> Result<(usize, String, f64), String> {
        let (rec_opt, pdir) = {
            let mut g = self.inner.lock();
            if let Some(st) = g.record_ticker_stop.take() {
                st.store(true, Ordering::Relaxed);
            }
            let pdir = {
                let base = self.packs_dir(&g.cfg, &g.data_root);
                if g.cur_dir.is_empty() { base } else { base.join(&g.cur_dir) }
            };
            (g.recorder.take(), pdir)
        };
        let Some(rec) = rec_opt else {
            return Err("当前没有进行中的内录".into());
        };
        let res = rec.stop_and_save(&pdir);
        self.emit_state();
        let (dst, dur) = res.map_err(|e| {
            notify::show_toast(
                "内录已停止（未保存）".into(),
                e.to_string(),
                notify::ToastTone::Info,
            );
            e.to_string()
        })?;
        let stem = dst.file_stem().unwrap_or_default().to_string_lossy().to_string();
        self.reload_packs(Some(stem.clone()));
        let idx = self.inner.lock().pack_idx;
        notify::show_toast(
            "内录已停止并保存".into(),
            format!("{stem} · {dur:.2}s"),
            notify::ToastTone::Success,
        );
        Ok((idx, stem, dur))
    }

    fn bootstrap(self: &Arc<Self>) {
        devices::ensure_com();
        let cable_mic = devices::find_cable_mic();
        let cable_spk = devices::find_cable_speaker();
        let (backup, rate, bits, auto_fix, auto_enter) = {
            let mut g = self.inner.lock();
            g.cable_mic = cable_mic.clone();
            g.cable_spk = cable_spk.clone();
            (
                g.backup_path.clone(),
                g.cfg.cable_rate,
                g.cfg.cable_bits,
                g.cfg.auto_fix_cable_format,
                g.cfg.auto_enter_pack_mode,
            )
        };
        if cable_mic.is_some() && cable_spk.is_some() {
            // 自动拉满 CABLE Input / Output 系统音量至 100%（0 dB），避免虚拟麦偏小声
            devices::ensure_cable_volumes_max();
            if auto_fix {
                let res = devices::ensure_cable_format(&backup, rate, bits, 2, true);
                self.inner.lock().format_notice = res.message;
            }
            self.ensure_cable_engine();
        } else {
            self.inner.lock().error = Some(
                "未检测到 VB-Cable 虚拟声卡（CABLE Output / CABLE Input）。请先安装驱动并重启电脑".into(),
            );
        }

        self.reload_packs(None);
        if let Some(cur) = devices::get_default_mic() {
            let mut g = self.inner.lock();
            g.mic_is_cable = cur.is_cable_mic();
            g.mic_name = cur.name;
        }
        if cable_mic.is_some() && cable_spk.is_some() && auto_enter {
            let auto_ret = self.inner.lock().cfg.auto_return_real_mic;
            if !auto_ret {
                self.enter_pack_mode();
            }
        }

        // Start global hotkeys
        let bindings = self.inner.lock().cfg.hotkeys.bindings_map();
        let me = self.clone();
        match HotkeyManager::start(&bindings, Arc::new(move |act| me.handle_hotkey(act))) {
            Ok(mgr) => {
                self.inner.lock().hotkeys_mgr = Some(mgr);
            }
            Err(e) => {
                self.inner.lock().error = Some(format!("全局热键注册失败：{e}"));
            }
        }
        self.emit_state();
    }

    fn start_monitor(self: &Arc<Self>) {
        let me = self.clone();
        thread::Builder::new()
            .name("vp-monitor".into())
            .spawn(move || {
                devices::ensure_com();
                let mut last_reopen = Instant::now() - Duration::from_secs(5);
                while !me.stop_flag.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(450));
                    if me.stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let Some(_dev_guard) = me.device_lock.try_lock() else {
                        // 正在手动切换模式，跳过本轮巡检避免互抢默认麦
                        continue;
                    };
                    let cable_mic = devices::find_cable_mic();
                    let cable_spk = devices::find_cable_speaker();
                    let mic = devices::get_default_mic();
                    let mut changed = false;

                    let (mode_on, stream_open) = {
                        let mut g = me.inner.lock();
                        let new_mic_name = mic.as_ref().map(|m| m.name.clone()).unwrap_or_default();
                        let new_is_cable = mic
                            .as_ref()
                            .and_then(|m| cable_mic.as_ref().map(|cm| m.id == cm.id))
                            .unwrap_or(false);
                        if g.mic_name != new_mic_name
                            || g.mic_is_cable != new_is_cable
                            || g.cable_mic != cable_mic
                            || g.cable_spk != cable_spk
                        {
                            changed = true;
                        }
                        // 如果 VB-Cable 恢复可用，自动清掉「未检测到 VB-Cable」报错
                        if cable_mic.is_some()
                            && cable_spk.is_some()
                            && g.error
                                .as_deref()
                                .map(|s| s.contains("未检测到 VB-Cable") || s.contains("VB-Cable 虚拟声卡不可用"))
                                .unwrap_or(false)
                        {
                            g.error = None;
                            changed = true;
                        }
                        g.cable_mic = cable_mic.clone();
                        g.cable_spk = cable_spk.clone();
                        g.mic_name = new_mic_name;
                        g.mic_is_cable = new_is_cable;
                        (
                            g.mode_on,
                            g.engine.as_ref().map(|e| e.is_open()).unwrap_or(false),
                        )
                    };

                    if !stream_open && last_reopen.elapsed() >= Duration::from_secs(2) && cable_spk.is_some() {
                        last_reopen = Instant::now();
                        me.ensure_cable_engine();
                        changed = true;
                    }

                    if mode_on {
                        if cable_mic.is_none() || cable_spk.is_none() {
                            me.inner.lock().error =
                                Some("VB-Cable 虚拟声卡不可用（被禁用或拔出）".into());
                            changed = true;
                        } else if let Some(cm) = &cable_mic {
                            let drifted = mic.as_ref().map(|m| m.id != cm.id).unwrap_or(true);
                            if drifted {
                                match devices::set_default_mic(&cm.id) {
                                    Ok(_) => {
                                        let mut g = me.inner.lock();
                                        g.mic_name = cm.name.clone();
                                        g.mic_is_cable = true;
                                        g.error = Some("默认输入曾被切回真麦，已自动恢复为 CABLE Output".into());
                                        g.recover_until = Some(Instant::now() + Duration::from_millis(2500));
                                        changed = true;
                                    }
                                    Err(e) => {
                                        me.inner.lock().error =
                                            Some(format!("默认输入被切回真麦，自动恢复失败：{e}"));
                                        changed = true;
                                    }
                                }
                            } else {
                                let clear = {
                                    let g = me.inner.lock();
                                    g.recover_until.map(|t| Instant::now() >= t).unwrap_or(false)
                                };
                                if clear {
                                    let mut g = me.inner.lock();
                                    g.recover_until = None;
                                    if g.error.as_deref().map(|s| s.contains("已自动恢复")).unwrap_or(false) {
                                        g.error = None;
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }

                    if changed {
                        me.emit_state();
                    }
                }
            })
            .ok();
    }
}

// ============================================================ Tauri Commands
#[tauri::command]
fn get_snapshot(state: tauri::State<'_, Arc<SharedApp>>) -> SnapshotDto {
    state.snapshot()
}

/// 规范化目录参数：去掉首尾斜杠、拒绝 .. 与盘符，统一正斜杠。
fn clean_rel_dir(raw: &str) -> Result<String, String> {
    let norm = raw.trim().replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|s| *s == ".." || s.contains(':')) {
        return Err("目录非法".into());
    }
    Ok(parts.join("/"))
}

/// 进入某个目录（相对 packs 根；空串 = 根目录）。
#[tauri::command]
fn set_dir(state: tauri::State<'_, Arc<SharedApp>>, dir: String) -> Result<(), String> {
    let clean = clean_rel_dir(&dir)?;
    {
        let mut g = state.inner.lock();
        if !clean.is_empty() {
            let pdir = state.packs_dir(&g.cfg, &g.data_root);
            if !pdir.join(&clean).is_dir() {
                return Err("目录不存在".into());
            }
        }
        g.cur_dir = clean;
    }
    state.emit_state();
    Ok(())
}

/// 返回上一级目录。
#[tauri::command]
fn dir_up(state: tauri::State<'_, Arc<SharedApp>>) {
    {
        let mut g = state.inner.lock();
        let cur = g.cur_dir.clone();
        g.cur_dir = cur.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default();
    }
    state.emit_state();
}

#[tauri::command]
fn select_pack(state: tauri::State<'_, Arc<SharedApp>>, index: usize) {
    state.select_pack(index);
}

#[tauri::command]
fn step_pack(state: tauri::State<'_, Arc<SharedApp>>, delta: isize) {
    state.step_pack(delta);
}

#[tauri::command]
fn toggle_mode(state: tauri::State<'_, Arc<SharedApp>>) {
    let app = state.inner().clone();
    thread::spawn(move || app.toggle_mode());
}

#[tauri::command]
fn play_current(state: tauri::State<'_, Arc<SharedApp>>) {
    state.inner().play_current();
}

#[tauri::command]
fn stop_playback(state: tauri::State<'_, Arc<SharedApp>>) {
    state.inner().stop_playback();
}

#[tauri::command]
fn seek_playback(state: tauri::State<'_, Arc<SharedApp>>, ratio: f64) {
    state.inner().seek_playback(ratio);
}

#[tauri::command]
fn set_playback_paused(state: tauri::State<'_, Arc<SharedApp>>, paused: bool) {
    state.inner().set_playback_paused(paused);
}

#[tauri::command]
fn play_from_ratio(state: tauri::State<'_, Arc<SharedApp>>, ratio: f64) {
    state.inner().play_from_ratio(ratio);
}

#[tauri::command]
fn toggle_preview(state: tauri::State<'_, Arc<SharedApp>>) {
    state.inner().toggle_preview();
}

#[tauri::command]
fn stop_preview(state: tauri::State<'_, Arc<SharedApp>>) {
    state.stop_preview();
    state.emit_state();
}

#[tauri::command]
fn preview_slice(
    state: tauri::State<'_, Arc<SharedApp>>,
    start_s: f64,
    end_s: f64,
) -> Result<(), String> {
    state.inner().preview_slice(start_s, end_s)
}

#[tauri::command]
fn refresh_packs(state: tauri::State<'_, Arc<SharedApp>>) -> SnapshotDto {
    state.reload_packs(None);
    state.snapshot()
}

/// 文件夹名校验（新建/重命名共用）：trim 后返回合法名；错误码 name_empty/bad_chars/dot/too_long。
fn validate_dir_name(name: &str) -> Result<String, String> {
    let raw = name.trim().to_string();
    if raw.is_empty() {
        return Err("name_empty".into());
    }
    if raw.chars().any(|c| "\\/:*?\"<>|".contains(c)) {
        return Err("name_bad_chars".into());
    }
    // 以 . 开头：遍历会跳过这类名字，建了也看不见，直接不让建
    if raw.starts_with('.') {
        return Err("name_dot".into());
    }
    if raw.chars().count() > 60 {
        return Err("name_too_long".into());
    }
    Ok(raw)
}

/// 在当前本地目录下新建子文件夹（仅建文件夹，不进入）。
/// 错误码：name_empty / name_bad_chars / name_dot / name_too_long / name_exists / 写磁盘失败：<原因>。
#[tauri::command]
fn create_dir(state: tauri::State<'_, Arc<SharedApp>>, name: String) -> Result<String, String> {
    let raw = validate_dir_name(&name)?;
    let (base_dir, cur) = {
        let g = state.inner.lock();
        (state.packs_dir(&g.cfg, &g.data_root), g.cur_dir.clone())
    };
    let parent = if cur.is_empty() { base_dir } else { base_dir.join(&cur) };
    if !parent.is_dir() {
        return Err("当前目录不存在".into());
    }
    let target = parent.join(&raw);
    // 同目录已有同名文件夹或同名语音包（<名>.wav）都算重名
    if target.exists() || parent.join(format!("{raw}.wav")).exists() {
        return Err("name_exists".into());
    }
    std::fs::create_dir(&target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            "name_exists".to_string()
        } else {
            format!("写磁盘失败：{e}")
        }
    })?;
    state.emit_state();
    Ok(raw)
}

/// 重命名文件夹（rel_path 为相对 packs 根的路径）。校验同新建；同名（同目录已有文件夹或同名 .wav）拒绝。
/// 当前目录在被改名目录内时跟着改前缀；改名后重载列表并保住当前选中包。
#[tauri::command]
fn rename_dir(state: tauri::State<'_, Arc<SharedApp>>, rel_path: String, new_name: String) -> Result<String, String> {
    let clean = clean_rel_dir(&rel_path)?;
    if clean.is_empty() {
        return Err("不能重命名根目录".into());
    }
    let new_clean = validate_dir_name(&new_name)?;
    let (old_name, parent_rel) = match clean.rsplit_once('/') {
        Some((p, n)) => (n.to_string(), p.to_string()),
        None => (clean.clone(), String::new()),
    };
    if new_clean == old_name {
        return Ok(new_clean);
    }
    let (packs_root, adir, cur_pack_name) = {
        let g = state.inner.lock();
        (
            state.packs_dir(&g.cfg, &g.data_root),
            state.adapt_dir(&g.cfg, &g.data_root),
            g.packs.get(g.pack_idx).map(|p| p.name.clone()),
        )
    };
    let parent = if parent_rel.is_empty() { packs_root.clone() } else { packs_root.join(&parent_rel) };
    let old_path = parent.join(&old_name);
    if !old_path.is_dir() {
        return Err("该文件夹不存在（可能已被删除）".into());
    }
    let new_path = parent.join(&new_clean);
    if new_path.exists() || parent.join(format!("{new_clean}.wav")).exists() {
        return Err("name_exists".into());
    }
    std::fs::rename(&old_path, &new_path).map_err(|e| format!("重命名失败：{e}"))?;
    // 旧名在各档位缓存里按旧相对目录镜像存放，清掉避免残留
    packs::purge_adapted(&adir, &parent_rel, &old_name);
    // 当前目录若在被改名目录内（或就是它），前缀跟着换
    {
        let mut g = state.inner.lock();
        if g.cur_dir == clean || g.cur_dir.starts_with(&format!("{clean}/")) {
            g.cur_dir = format!("{}{}", parent_rel_with_slash(&parent_rel, &new_clean), &g.cur_dir[clean.len()..]);
        }
    }
    state.reload_packs(cur_pack_name);
    Ok(new_clean)
}

fn parent_rel_with_slash(parent_rel: &str, name: &str) -> String {
    if parent_rel.is_empty() { name.to_string() } else { format!("{parent_rel}/{name}") }
}

/// 把目录移入 Windows 回收站。回收站不可用就报错不删——不静默永久删除（§10.3）。
fn move_to_trash(path: &std::path::Path) -> Result<(), String> {
    let ps_path = path.to_string_lossy().replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('{ps_path}', 'OnlyErrorDialogs', 'SendToRecycleBin')"
    );
    let st = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status();
    match st {
        Ok(s) if s.success() && !path.exists() => Ok(()),
        Ok(s) => Err(format!("回收站操作没有完成（退出码 {}），已取消删除", s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()))),
        Err(e) => Err(format!("无法调用回收站：{e}，已取消删除")),
    }
}

#[derive(Clone, serde::Serialize)]
pub struct DirStatsDto {
    pub rel_path: String,
    pub packs: usize,
    pub subdirs: usize,
}

/// 删除确认用：递归统计该目录里的语音包数 + 子文件夹数（全深度）。
#[tauri::command]
fn dir_stats(state: tauri::State<'_, Arc<SharedApp>>, rel_path: String) -> Result<DirStatsDto, String> {
    let clean = clean_rel_dir(&rel_path)?;
    if clean.is_empty() {
        return Err("不能统计根目录".into());
    }
    let (root, exists) = {
        let g = state.inner.lock();
        let root = state.packs_dir(&g.cfg, &g.data_root);
        (root.clone(), root.join(&clean).is_dir())
    };
    if !exists {
        return Err("该文件夹不存在（可能已被删除）".into());
    }
    let (packs, subdirs) = packs::count_recursive(&root.join(&clean));
    Ok(DirStatsDto { rel_path: clean, packs, subdirs })
}

/// 删除文件夹（rel_path 相对 packs 根，非空目录连子目录一起）。优先移入回收站。
/// 当前目录在被删目录内时退回被删目录的父级；正在播的包在被删目录内时停播。
#[tauri::command]
fn delete_dir(state: tauri::State<'_, Arc<SharedApp>>, rel_path: String) -> Result<(), String> {
    let clean = clean_rel_dir(&rel_path)?;
    if clean.is_empty() {
        return Err("不能删除根目录".into());
    }
    let (packs_root, adir, victims) = {
        let g = state.inner.lock();
        let root = state.packs_dir(&g.cfg, &g.data_root);
        // 安全：目标必须在 packs 根之内
        let target = root.join(&clean);
        if !target.is_dir() {
            return Err("该文件夹不存在（可能已被删除）".into());
        }
        let v: Vec<(String, String)> = g
            .packs
            .iter()
            .filter(|p| p.rel_dir == clean || p.rel_dir.starts_with(&format!("{clean}/")))
            .map(|p| (p.rel_dir.clone(), p.name.clone()))
            .collect();
        (root, state.adapt_dir(&g.cfg, &g.data_root), v)
    };
    let target = packs_root.join(&clean);
    move_to_trash(&target)?;
    for (rel_dir, stem) in &victims {
        packs::purge_adapted(&adir, rel_dir, stem);
    }
    // .playing/试听善后 + 选中落点：先算「下一个存活的包」，算不出用上一个；都没有传 None
    let (stop_preview, preserve_next) = {
        let g = state.inner.lock();
        let victim_names: Vec<&String> = victims.iter().map(|(_, n)| n).collect();
        let is_victim = |name: &str| victim_names.iter().any(|n| *n == &name);
        let stop_pv = g.preview_pack.as_ref().map(|n| is_victim(n)).unwrap_or(false);
        let mut next_name: Option<String> = None;
        if let Some(cur) = g.packs.get(g.pack_idx) {
            if is_victim(&cur.name) {
                // 下一个存活（旧顺序往后找）
                for p in g.packs.iter().skip(g.pack_idx + 1) {
                    if !is_victim(&p.name) { next_name = Some(p.name.clone()); break; }
                }
                if next_name.is_none() {
                    // 没有下一个则上一个存活
                    for p in g.packs.iter().take(g.pack_idx).rev() {
                        if !is_victim(&p.name) { next_name = Some(p.name.clone()); break; }
                    }
                }
            }
        }
        (stop_pv, next_name)
    };
    if stop_preview {
        state.stop_preview();
    }
    {
        let mut g = state.inner.lock();
        let victim_names: Vec<&String> = victims.iter().map(|(_, n)| n).collect();
        if let Some(cur) = g.packs.get(g.pack_idx) {
            if victim_names.iter().any(|n| *n == &cur.name) {
                if let Some(e) = g.engine.as_ref() { e.stop(); }
                g.playing_pack = None;
                g.playing_dur_s = None;
                g.play_gen = g.play_gen.wrapping_add(1);
            }
        }
        if g.cur_dir == clean || g.cur_dir.starts_with(&format!("{clean}/")) {
            g.cur_dir = clean.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
        }
    }
    state.reload_packs(preserve_next.or_else(|| {
        let g = state.inner.lock();
        // 选中包没被删：保住它（None 时 reload 会按当前下标名找，这里显式给名更稳）
        g.packs.get(g.pack_idx).map(|p| p.name.clone())
    }));
    Ok(())
}

#[tauri::command]
fn get_waveform(state: tauri::State<'_, Arc<SharedApp>>, index: usize) -> Result<WaveformDto, String> {
    let (src, name, dur) = {
        let g = state.inner.lock();
        let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
        (p.source_path.clone(), p.name.clone(), p.duration_s)
    };
    let (peaks, real_dur) = packs::load_waveform_peaks(&src, 160).map_err(|e| e.to_string())?;
    Ok(WaveformDto {
        pack_idx: index,
        name,
        duration_s: if real_dur > 0.0 { real_dur } else { dur },
        peaks,
    })
}

#[tauri::command]
fn import_packs(state: tauri::State<'_, Arc<SharedApp>>) -> Result<Vec<String>, String> {
    let files = rfd::FileDialog::new()
        .set_title("选择要导入的语音包")
        .add_filter("音频文件", &["wav", "mp3"])
        .pick_files();
    let Some(list) = files else {
        return Ok(Vec::new());
    };
    let pdir = {
        let g = state.inner.lock();
        let base = state.packs_dir(&g.cfg, &g.data_root);
        if g.cur_dir.is_empty() { base } else { base.join(&g.cur_dir) }
    };
    let mut imported = Vec::new();
    let mut last_stem: Option<String> = None;
    for fp in list {
        let dst = packs::import_pack(&fp, &pdir).map_err(|e| e.to_string())?;
        let stem = dst.file_stem().unwrap_or_default().to_string_lossy().to_string();
        imported.push(dst.file_name().unwrap_or_default().to_string_lossy().to_string());
        last_stem = Some(stem);
    }
    state.reload_packs(last_stem);
    Ok(imported)
}

#[tauri::command]
fn save_trim(
    state: tauri::State<'_, Arc<SharedApp>>,
    start_s: f64,
    end_s: f64,
) -> Result<String, String> {
    let (src, pdir) = {
        let g = state.inner.lock();
        let p = g.packs.get(g.pack_idx).ok_or_else(|| "没有选中的语音包".to_string())?;
        // 裁剪结果落在源包自己所在的目录
        let dir = p.source_path.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| state.packs_dir(&g.cfg, &g.data_root));
        (p.source_path.clone(), dir)
    };
    let (dst, dur) = packs::trim_wav_to_new(&src, &pdir, start_s, end_s, 6.0).map_err(|e| e.to_string())?;
    let stem = dst.file_stem().unwrap_or_default().to_string_lossy().to_string();
    state.reload_packs(Some(stem.clone()));
    Ok(format!("{stem}.wav（{dur:.2}s）"))
}

#[tauri::command]
fn set_hotkeys_paused(paused: bool) {
    HotkeyManager::set_paused(paused);
}

#[tauri::command]
fn update_hotkey(
    state: tauri::State<'_, Arc<SharedApp>>,
    action: String,
    combo: String,
) -> Result<HotkeysConfig, String> {
    let normalized = combo.trim().to_lowercase();
    let mut cfg = state.inner.lock().cfg.clone();
    match action.as_str() {
        "play" => cfg.hotkeys.play = normalized,
        "preview" => cfg.hotkeys.preview = normalized,
        "toggle_mode" => cfg.hotkeys.toggle_mode = normalized,
        "quit" => cfg.hotkeys.quit = normalized,
        "next_pack" => cfg.hotkeys.next_pack = normalized,
        "prev_pack" => cfg.hotkeys.prev_pack = normalized,
        "record" => cfg.hotkeys.record = normalized,
        _ => return Err(format!("不支持的热键动作：{action}")),
    }
    let map = cfg.hotkeys.bindings_map();
    HotkeyManager::update_bindings(&map).map_err(|e| e.to_string())?;
    let cfg_path = state.inner.lock().config_path.clone();
    config::save_config(&cfg_path, &cfg).map_err(|e| e.to_string())?;
    state.inner.lock().cfg = cfg.clone();
    state.emit_state();
    Ok(cfg.hotkeys)
}

#[tauri::command]
fn update_audio_settings(
    state: tauri::State<'_, Arc<SharedApp>>,
    play_done_beep: Option<bool>,
    play_done_toast: Option<bool>,
    auto_return_real_mic: Option<bool>,
    monitor_during_play: Option<bool>,
    target_rms_dbfs: Option<f64>,
    peak_ceiling_dbfs: Option<f64>,
    loudness_preset: Option<String>,
    pre_roll_ms: Option<f64>,
    wechat_adapt: Option<bool>,
    auto_fix_cable_format: Option<bool>,
    ai_device: Option<String>,
) -> Result<SnapshotDto, String> {
    let mut need_reload = false;
    let cfg_path;
    let new_cfg;
    {
        let mut g = state.inner.lock();
        if let Some(v) = ai_device {
            let norm = v.trim().to_lowercase();
            if matches!(norm.as_str(), "gpu" | "igpu" | "cpu") {
                g.cfg.ai_device = norm;
            }
        }
        if let Some(v) = play_done_beep {
            g.cfg.play_done_beep = v;
        }
        if let Some(v) = play_done_toast {
            g.cfg.play_done_toast = v;
        }
        if let Some(v) = auto_return_real_mic {
            g.cfg.auto_return_real_mic = v;
        }
        if let Some(v) = monitor_during_play {
            g.cfg.monitor_during_play = v;
        }
        if let Some(v) = target_rms_dbfs {
            let clamped = v.clamp(-36.0, -8.0);
            if (g.cfg.target_rms_dbfs - clamped).abs() > 0.01 {
                g.cfg.target_rms_dbfs = clamped;
                need_reload = true;
            }
        }
        if let Some(v) = peak_ceiling_dbfs {
            let clamped = v.clamp(-9.0, -0.5);
            if (g.cfg.peak_ceiling_dbfs - clamped).abs() > 0.01 {
                g.cfg.peak_ceiling_dbfs = clamped;
                need_reload = true;
            }
        }
        if let Some(v) = loudness_preset {
            let norm = v.trim().to_lowercase();
            let next = if norm.is_empty() || norm == "custom" {
                None
            } else {
                Some(norm)
            };
            if g.cfg.loudness_preset != next {
                g.cfg.loudness_preset = next;
                // 切进/切出原生直推必须重载：决定走不走适配链
                need_reload = true;
            }
        }
        if let Some(v) = pre_roll_ms {
            let clamped = v.clamp(0.0, 200.0);
            g.cfg.pre_roll_ms = clamped;
            if let Some(e) = g.engine.as_mut() {
                e.pre_roll_ms = clamped;
            }
        }
        if let Some(v) = wechat_adapt {
            if g.cfg.wechat_adapt != v {
                g.cfg.wechat_adapt = v;
                need_reload = true;
            }
        }
        if let Some(v) = auto_fix_cable_format {
            g.cfg.auto_fix_cable_format = v;
        }
        cfg_path = g.config_path.clone();
        new_cfg = g.cfg.clone();
    }
    config::save_config(&cfg_path, &new_cfg).map_err(|e| e.to_string())?;
    if need_reload {
        // 先把新档位配置推给 UI（高亮/读数立刻变）
        state.emit_state();
        if state.inner().adapt_cache_ready_for_cfg() {
            // 切回算过的档位：整库命中缓存，同步秒切，不闪「正在应用」
            state.reload_packs(None);
        } else {
            // 没算过：重活丢后台，命令立刻返回让 UI 先响应
            state.inner().reload_packs_async(None);
        }
    } else {
        state.emit_state();
    }
    Ok(state.snapshot())
}

#[tauri::command]
fn test_done_chime(state: tauri::State<'_, Arc<SharedApp>>) {
    let me = state.inner().clone();
    thread::spawn(move || me.play_done_chime());
}

#[tauri::command]
fn test_done_toast(state: tauri::State<'_, Arc<SharedApp>>) {
    let (name, dur) = {
        let g = state.inner.lock();
        g.packs
            .get(g.pack_idx)
            .map(|p| (p.name.clone(), p.duration_s))
            .unwrap_or_else(|| ("01_打招呼".into(), 5.58))
    };
    notify::show_done_toast("已播完，可以松开发送".into(), format!("{name} · {dur:.2}s"));
}

#[tauri::command]
fn start_loopback_record(state: tauri::State<'_, Arc<SharedApp>>) -> Result<String, String> {
    state.inner().start_record_internal()
}

#[tauri::command]
fn stop_loopback_record(state: tauri::State<'_, Arc<SharedApp>>) -> Result<serde_json::Value, String> {
    let (idx, stem, dur) = state.stop_record_internal()?;
    Ok(serde_json::json!({ "index": idx, "name": stem, "duration_s": dur }))
}

/// 模型下载状态结构化结果（批量导入逐行用 + 通用回执共用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportLineResult {
    pub entry: String,
    pub ok: bool,
    pub message: String,
}

/// 通用模型下载：后台线程，按官方源→备源回退；进度走 state-changed 快照
/// （models[].downloading/current_source/error），不另造事件通道。
#[tauri::command]
fn download_model(state: tauri::State<'_, Arc<SharedApp>>, model_id: String) -> Result<SnapshotDto, String> {
    let def = modeldl::MODEL_DEFS
        .iter()
        .find(|d| d.id == model_id)
        .ok_or_else(|| format!("未知模型：{model_id}"))?
        .clone();
    let (root, custom, already) = {
        let mut g = state.inner.lock();
        if g.model_downloading.contains(def.id) {
            (g.data_root.clone(), Vec::new(), true)
        } else {
            g.model_downloading.insert(def.id.to_string());
            g.model_errors.remove(def.id);
            (g.data_root.clone(), modeldl::load_custom_sources(&g.data_root), false)
        }
    };
    if already {
        return Ok(state.snapshot());
    }
    let shared = state.inner().clone();
    let def_bg = def.clone();
    std::thread::spawn(move || {
        let me = shared.clone();
        let res = modeldl::download_model(&root, &def_bg, &custom, |label| {
            let mut g = me.inner.lock();
            g.model_current_source.insert(def_bg.id.to_string(), label.to_string());
            drop(g);
            me.emit_state();
        });
        let mut g = shared.inner.lock();
        g.model_downloading.remove(def_bg.id);
        match &res {
            Ok(label) => {
                g.model_current_source.insert(def_bg.id.to_string(), label.clone());
                g.model_errors.remove(def_bg.id);
            }
            Err(e) => {
                g.model_errors.insert(def_bg.id.to_string(), e.clone());
            }
        }
        drop(g);
        shared.emit_state();
    });
    Ok(state.snapshot())
}

/// 自定义备源增删/重置。官方源不可删（前端不给入口，后端再拦一道）。
#[tauri::command]
fn add_model_source(state: tauri::State<'_, Arc<SharedApp>>, url: String) -> Result<SnapshotDto, String> {
    let url = url.trim().to_string();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("备源地址必须是 http/https 链接".into());
    }
    let g = state.inner.lock();
    let mut list = modeldl::load_custom_sources(&g.data_root);
    if !list.contains(&url) {
        list.push(url);
    }
    modeldl::save_custom_sources(&g.data_root, &list)?;
    drop(g);
    Ok(state.snapshot())
}

#[tauri::command]
fn remove_model_source(state: tauri::State<'_, Arc<SharedApp>>, url: String) -> Result<SnapshotDto, String> {
    let url = url.trim().to_string();
    let g = state.inner.lock();
    let mut list = modeldl::load_custom_sources(&g.data_root);
    list.retain(|u| u != &url);
    modeldl::save_custom_sources(&g.data_root, &list)?;
    drop(g);
    Ok(state.snapshot())
}

#[tauri::command]
fn reset_model_sources(state: tauri::State<'_, Arc<SharedApp>>) -> Result<SnapshotDto, String> {
    let g = state.inner.lock();
    modeldl::save_custom_sources(&g.data_root, &[])?;
    drop(g);
    Ok(state.snapshot())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ZipPreviewDto {
    pub zip_path: String,
    pub items: Vec<packs::ZipItemDto>,
}

/// ZIP 导入预览：弹系统文件框选 zip，返回清单（不落盘）。
#[tauri::command]
fn preview_zip_import() -> Result<Option<ZipPreviewDto>, String> {
    let file = rfd::FileDialog::new()
        .set_title("选择要导入的 ZIP 语音包")
        .add_filter("ZIP 文件", &["zip"])
        .pick_file();
    let Some(path) = file else {
        return Ok(None);
    };
    let items = packs::zip_preview(&path).map_err(|e| format!("打开 ZIP 失败：{e}"))?;
    Ok(Some(ZipPreviewDto { zip_path: path.to_string_lossy().to_string(), items }))
}

/// ZIP 批量导入：items 每项 {entry, import_name}，逐行回 ok/message。
#[tauri::command]
fn import_zip_batch(
    state: tauri::State<'_, Arc<SharedApp>>,
    zip_path: String,
    items: Vec<serde_json::Value>,
) -> Result<Vec<ImportLineResult>, String> {
    let pdir = {
        let g = state.inner.lock();
        let base = state.packs_dir(&g.cfg, &g.data_root);
        if g.cur_dir.is_empty() { base } else { base.join(&g.cur_dir) }
    };
    let zp = std::path::PathBuf::from(&zip_path);
    let mut results = Vec::new();
    let mut last_stem: Option<String> = None;
    for it in &items {
        let entry = it["entry"].as_str().unwrap_or("");
        let name = it["import_name"].as_str().unwrap_or("");
        if entry.is_empty() || name.trim().is_empty() {
            results.push(ImportLineResult { entry: entry.to_string(), ok: false, message: "条目或导入名为空".into() });
            continue;
        }
        // ZIP 内子目录 → 在当前目录下按结构建子文件夹（最多 3 层；非法路径直接拒绝）
        let rel = match packs::zip_rel_dir(entry) {
            Ok(d) => d,
            Err(e) => {
                results.push(ImportLineResult { entry: entry.to_string(), ok: false, message: e });
                continue;
            }
        };
        let target_dir = if rel.is_empty() { pdir.clone() } else { pdir.join(&rel) };
        match packs::zip_import_entry(&zp, entry, name, &target_dir) {
            Ok(dst) => {
                last_stem = Some(dst.file_stem().unwrap_or_default().to_string_lossy().to_string());
                results.push(ImportLineResult { entry: entry.to_string(), ok: true, message: dst.file_name().unwrap_or_default().to_string_lossy().to_string() });
            }
            Err(e) => results.push(ImportLineResult { entry: entry.to_string(), ok: false, message: e.to_string() }),
        }
    }
    if last_stem.is_some() {
        state.reload_packs(last_stem);
    }
    Ok(results)
}

#[tauri::command]
fn rename_pack(
    state: tauri::State<'_, Arc<SharedApp>>,
    index: usize,
    new_name: String,
) -> Result<String, String> {
    let clean: String = new_name
        .trim()
        .trim_end_matches(".wav")
        .trim_end_matches(".WAV")
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let clean = clean.trim().to_string();
    if clean.is_empty() {
        return Err("名称不能为空".into());
    }
    let (old_src, old_name, rel_dir, adir) = {
        let g = state.inner.lock();
        let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
        (
            p.source_path.clone(),
            p.name.clone(),
            p.rel_dir.clone(),
            state.adapt_dir(&g.cfg, &g.data_root),
        )
    };
    if clean == old_name {
        return Ok(clean);
    }
    // 重命名留在包自己所在的目录
    let new_src = old_src.parent().map(|d| d.join(format!("{clean}.wav"))).unwrap_or_else(|| std::path::PathBuf::from(format!("{clean}.wav")));
    if new_src.exists() {
        return Err(format!("已存在同名语音包「{clean}」"));
    }
    std::fs::rename(&old_src, &new_src).map_err(|e| format!("重命名失败：{e}"))?;
    // 旧名字在所有档位缓存目录里的适配文件一并清掉
    packs::purge_adapted(&adir, &rel_dir, &old_name);
    state.reload_packs(Some(clean.clone()));
    Ok(clean)
}

#[tauri::command]
fn delete_pack(state: tauri::State<'_, Arc<SharedApp>>, index: usize) -> Result<(), String> {
    state.stop_preview();
    let (src, adapted, name, rel_dir, adir) = {
        let mut g = state.inner.lock();
        let (src, adapted, name, rel_dir) = {
            let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
            (
                p.source_path.clone(),
                if p.adapted { Some(p.path.clone()) } else { None },
                p.name.clone(),
                p.rel_dir.clone(),
            )
        };
        if g.playing_pack.as_deref() == Some(name.as_str()) {
            if let Some(e) = g.engine.as_ref() {
                e.stop();
            }
            g.playing_pack = None;
            g.playing_dur_s = None;
        }
        (src, adapted, name, rel_dir, state.adapt_dir(&g.cfg, &g.data_root))
    };
    if src.exists() {
        std::fs::remove_file(&src).map_err(|e| format!("删除失败：{e}"))?;
    }
    if let Some(ad) = adapted {
        if ad != src && ad.exists() {
            let _ = std::fs::remove_file(&ad);
        }
    }
    // 这个包在所有档位缓存目录里的适配文件 + manifest 记录一并清掉
    packs::purge_adapted(&adir, &rel_dir, &name);
    state.reload_packs(None);
    Ok(())
}

#[tauri::command]
fn export_pack_wav(
    state: tauri::State<'_, Arc<SharedApp>>,
    index: usize,
    start_s: Option<f64>,
    end_s: Option<f64>,
) -> Result<Option<String>, String> {
    let (src, name) = {
        let g = state.inner.lock();
        let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
        (p.source_path.clone(), p.name.clone())
    };
    let suggested = format!("{name}.wav");
    let Some(dst) = rfd::FileDialog::new()
        .set_title("导出语音包音频（WAV）")
        .add_filter("WAV 音频文件", &["wav"])
        .set_file_name(&suggested)
        .save_file()
    else {
        return Ok(None);
    };
    let final_dst = if dst.extension().is_none() {
        dst.with_extension("wav")
    } else {
        dst
    };
    // 如果传入了裁剪区间则导出裁剪段，否则直接原样导出 WAV
    if let (Some(a), Some(b)) = (start_s, end_s) {
        let (stereo, sr, _) = packs::decode_audio_stereo(&src).map_err(|e| e.to_string())?;
        let total_dur = (stereo.len() / 2) as f64 / sr as f64;
        if a > 0.02 || (total_dur - b).abs() > 0.02 {
            let seg = packs::slice_stereo_samples(&stereo, sr, a, b);
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: sr,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&final_dst, spec).map_err(|e| e.to_string())?;
            for s in seg {
                w.write_sample((s.clamp(-1.0, 1.0) * 32767.0).round() as i16)
                    .map_err(|e| e.to_string())?;
            }
            w.finalize().map_err(|e| e.to_string())?;
            return Ok(Some(final_dst.display().to_string()));
        }
    }
    std::fs::copy(&src, &final_dst).map_err(|e| format!("导出失败：{e}"))?;
    Ok(Some(final_dst.display().to_string()))
}

#[tauri::command]
fn extract_vocals_pack(
    state: tauri::State<'_, Arc<SharedApp>>,
    app: AppHandle,
    index: usize,
) -> Result<String, String> {
    let (src, pdir, root, name, ai_device) = {
        let g = state.inner.lock();
        let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
        (
            p.source_path.clone(),
            // 产物落在源包所在目录
            p.source_path.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| state.packs_dir(&g.cfg, &g.data_root)),
            g.data_root.clone(),
            p.name.clone(),
            g.cfg.ai_device.clone(),
        )
    };
    let me = state.inner().clone();
    let app_ev = app.clone();
    let name_bg = name.clone();
    thread::spawn(move || {
        let _ = app_ev.emit(
            "dereverb-progress",
            serde_json::json!({ "active": true, "pct": 0.02, "label": format!("正在准备提取纯人声：{name_bg}") }),
        );
        let res = dereverb::extract_vocals_file(&root, &src, &pdir, &ai_device, |pct, label| {
            let _ = app_ev.emit(
                "dereverb-progress",
                serde_json::json!({ "active": true, "pct": pct, "label": label }),
            );
        });
        match res {
            Ok(dst) => {
                let stem = dst.file_stem().unwrap_or_default().to_string_lossy().to_string();
                me.reload_packs(Some(stem.clone()));
                let _ = app_ev.emit(
                    "dereverb-progress",
                    serde_json::json!({ "active": false, "ok": true, "msg": format!("已提取纯人声：{stem}") }),
                );
            }
            Err(e) => {
                let _ = app_ev.emit(
                    "dereverb-progress",
                    serde_json::json!({ "active": false, "ok": false, "error": e.to_string() }),
                );
            }
        }
    });
    Ok(name)
}

#[tauri::command]
fn dereverb_pack(
    state: tauri::State<'_, Arc<SharedApp>>,
    app: AppHandle,
    index: usize,
) -> Result<String, String> {
    let (src, pdir, root, name, ai_device) = {
        let g = state.inner.lock();
        let p = g.packs.get(index).ok_or_else(|| "语音包不存在".to_string())?;
        (
            p.source_path.clone(),
            // 产物落在源包所在目录
            p.source_path.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| state.packs_dir(&g.cfg, &g.data_root)),
            g.data_root.clone(),
            p.name.clone(),
            g.cfg.ai_device.clone(),
        )
    };
    let me = state.inner().clone();
    let app_ev = app.clone();
    let name_bg = name.clone();
    thread::spawn(move || {
        let _ = app_ev.emit(
            "dereverb-progress",
            serde_json::json!({ "active": true, "pct": 0.02, "label": format!("正在准备去回响：{name_bg}") }),
        );
        let res = dereverb::dereverb_file(&root, &src, &pdir, &ai_device, |pct, label| {
            let _ = app_ev.emit(
                "dereverb-progress",
                serde_json::json!({ "active": true, "pct": pct, "label": label }),
            );
        });
        match res {
            Ok(dst) => {
                let stem = dst.file_stem().unwrap_or_default().to_string_lossy().to_string();
                me.reload_packs(Some(stem.clone()));
                let _ = app_ev.emit(
                    "dereverb-progress",
                    serde_json::json!({ "active": false, "ok": true, "name": stem }),
                );
            }
            Err(e) => {
                let _ = app_ev.emit(
                    "dereverb-progress",
                    serde_json::json!({ "active": false, "ok": false, "error": e.to_string() }),
                );
            }
        }
    });
    Ok(name)
}

#[tauri::command]
fn cancel_loopback_record(state: tauri::State<'_, Arc<SharedApp>>) {
    let rec_opt = {
        let mut g = state.inner.lock();
        if let Some(st) = g.record_ticker_stop.take() {
            st.store(true, Ordering::Relaxed);
        }
        g.recorder.take()
    };
    if let Some(rec) = rec_opt {
        rec.cancel();
        notify::show_toast("已取消本次内录".into(), "未保存音频文件".into(), notify::ToastTone::Info);
    }
    state.emit_state();
}

#[tauri::command]
fn quit_app(state: tauri::State<'_, Arc<SharedApp>>, app: AppHandle) {
    state.restore_real_mic_on_exit();
    app.exit(0);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let data_root = config::resolve_data_root();
    let config_path = data_root.join("config.json");
    let state_path = data_root.join("state.json");
    let backup_path = data_root.join("cable_format_backup.json");
    let cfg = config::load_config(&config_path);

    let shared = Arc::new(SharedApp {
        inner: Mutex::new(RuntimeState {
            data_root,
            config_path,
            state_path,
            backup_path,
            cfg,
            packs: Vec::new(),
            load_errors: Vec::new(),
            dir_errors: Vec::new(),
            pack_idx: 0,
            cur_dir: String::new(),
            applying_packs: false,
            mode_on: false,
            error: None,
            recover_until: None,
            format_notice: None,
            cable_mic: None,
            cable_spk: None,
            real_mic: None,
            mic_name: String::new(),
            mic_is_cable: false,
            stream_ok: false,
            engine_error: None,
            engine: None,
            preview: None,
            preview_kind: None,
            preview_pack: None,
            preview_dur_s: None,
            transitioning: false,
            last_play: None,
            playing_pack: None,
            playing_dur_s: None,
            play_gen: 0,
            model_downloading: std::collections::HashSet::new(),
            model_current_source: std::collections::BTreeMap::new(),
            model_errors: std::collections::BTreeMap::new(),
            recorder: None,
            record_ticker_stop: None,
            hotkeys_mgr: None,
        }),
        device_lock: Mutex::new(()),
        stop_flag: AtomicBool::new(false),
        app_handle: Mutex::new(None),
        reload_lock: Mutex::new(()),
        reload_gen: AtomicU64::new(0),
    });

    let shared_setup = shared.clone();
    let shared_close = shared.clone();

    tauri::Builder::default()
        .manage(shared.clone())
        .setup(move |app| {
            *shared_setup.app_handle.lock() = Some(app.handle().clone());
            let s_boot = shared_setup.clone();
            thread::spawn(move || {
                s_boot.bootstrap();
                s_boot.start_monitor();
            });
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { .. } = event {
                    shared_close.restore_real_mic_on_exit();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            set_dir,
            dir_up,
            select_pack,
            step_pack,
            toggle_mode,
            play_current,
            stop_playback,
            seek_playback,
            set_playback_paused,
            play_from_ratio,
            toggle_preview,
            stop_preview,
            preview_slice,
            refresh_packs,
            create_dir,
            rename_dir,
            delete_dir,
            dir_stats,
            get_waveform,
            import_packs,
            save_trim,
            set_hotkeys_paused,
            update_hotkey,
            update_audio_settings,
            test_done_chime,
            test_done_toast,
            start_loopback_record,
            stop_loopback_record,
            cancel_loopback_record,
            rename_pack,
            download_model,
            add_model_source,
            remove_model_source,
            reset_model_sources,
            preview_zip_import,
            import_zip_batch,
            delete_pack,
            export_pack_wav,
            extract_vocals_pack,
            dereverb_pack,
            quit_app,
        ])
        .run(tauri::generate_context!())
        .expect("启动 Tauri 应用失败");
}
