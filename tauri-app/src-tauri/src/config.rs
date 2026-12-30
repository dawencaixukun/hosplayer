use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub play: String,
    pub preview: String,
    pub toggle_mode: String,
    pub quit: String,
    pub next_pack: String,
    pub prev_pack: String,
    #[serde(default = "default_record_hk")]
    pub record: String,
    pub select_template: String,
    pub select_count: usize,
}

fn default_record_hk() -> String {
    "f6".into()
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            play: "f8".into(),
            preview: "f7".into(),
            toggle_mode: "f9".into(),
            quit: "f10".into(),
            next_pack: "alt+]".into(),
            prev_pack: "alt+[".into(),
            record: "f6".into(),
            select_template: "alt+{n}".into(),
            select_count: 9,
        }
    }
}

impl HotkeysConfig {
    pub fn bindings_map(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("play".into(), self.play.trim().to_lowercase());
        m.insert("preview".into(), self.preview.trim().to_lowercase());
        m.insert("toggle_mode".into(), self.toggle_mode.trim().to_lowercase());
        m.insert("quit".into(), self.quit.trim().to_lowercase());
        m.insert("next_pack".into(), self.next_pack.trim().to_lowercase());
        m.insert("prev_pack".into(), self.prev_pack.trim().to_lowercase());
        m.insert("record".into(), self.record.trim().to_lowercase());
        let tmpl = self.select_template.trim().to_lowercase();
        for n in 1..=self.select_count.clamp(1, 9) {
            m.insert(format!("select_{n}"), tmpl.replace("{n}", &n.to_string()));
        }
        m
    }
}

fn default_true() -> bool {
    true
}

fn default_ai_device() -> String {
    "gpu".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub hotkeys: HotkeysConfig,
    pub pre_roll_ms: f64,
    pub post_roll_ms: f64,
    pub target_rms_dbfs: f64,
    pub peak_ceiling_dbfs: f64,
    pub wechat_adapt: bool,
    pub adapt_lowpass_hz: f64,
    pub adapt_highpass_hz: f64,
    pub adapt_transition_hz: f64,
    pub adapt_dir: String,
    pub min_pack_seconds: f64,
    pub auto_enter_pack_mode: bool,
    pub auto_fix_cable_format: bool,
    pub cable_rate: u32,
    pub cable_bits: u16,
    pub packs_dir: String,
    #[serde(default = "default_true")]
    pub play_done_beep: bool,
    #[serde(default = "default_true")]
    pub play_done_toast: bool,
    #[serde(default)]
    pub auto_return_real_mic: bool,
    #[serde(default = "default_true")]
    pub monitor_during_play: bool,
    #[serde(default = "default_ai_device")]
    pub ai_device: String,
    /// 响度档位名（steady/clear/lively/loud）；手动滑杆改值后为 None(custom)。
    /// 只是 UI 初始选中态，target_rms/peak 两值本身不写死、随时可改。
    #[serde(default)]
    pub loudness_preset: Option<String>,
}

/// hosplayer 配置文件版本标记：写入 config.json 的 `_config_schema`，
/// 防止旧 Python 版共写同一文件时静默覆盖（发现版本不符时以本文件值为准）。
pub const CONFIG_SCHEMA: u32 = 2;
pub const CONFIG_APP: &str = "hosplayer";

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkeys: HotkeysConfig::default(),
            pre_roll_ms: 50.0,
            post_roll_ms: 150.0,
            // 仅初始默认档（稳妥档），界面可自由切换、滑杆可自定义，不写死
            target_rms_dbfs: -24.0,
            peak_ceiling_dbfs: -3.0,
            wechat_adapt: true,
            adapt_lowpass_hz: 7800.0,
            adapt_highpass_hz: 120.0,
            adapt_transition_hz: 800.0,
            adapt_dir: "adapted".into(),
            min_pack_seconds: 1.5,
            auto_enter_pack_mode: true,
            auto_fix_cable_format: true,
            cable_rate: 48000,
            cable_bits: 16,
            packs_dir: "packs".into(),
            play_done_beep: true,
            play_done_toast: true,
            auto_return_real_mic: false,
            monitor_during_play: true,
            ai_device: "gpu".into(),
            loudness_preset: Some("steady".into()),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppStatePersist {
    pub real_mic_id: Option<String>,
}

/// 智能定位数据根目录（兼容：exe 同目录 / 当前工作目录 / 开发期上级目录）。
pub fn resolve_data_root() -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
            // dev build: tauri-app/src-tauri/target/debug/ -> walk up
            let mut cur = dir.to_path_buf();
            for _ in 0..5 {
                if let Some(p) = cur.parent() {
                    candidates.push(p.to_path_buf());
                    cur = p.to_path_buf();
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.clone());
        if let Some(p) = cwd.parent() {
            candidates.push(p.to_path_buf());
        }
    }
    for c in &candidates {
        if c.join("packs").is_dir() && c.join("config.json").is_file() {
            return c.clone();
        }
    }
    for c in &candidates {
        if c.join("packs").is_dir() || c.join("config.json").is_file() {
            return c.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 本次读到的 config.json 是否带 hosplayer 自己的版本标记。
/// false = 文件不存在、标记缺失或被旧版/外部工具改写（Python 共写即属此类）；
/// 前端据此标红「配置来源异常」，区分于合法的自定义档（loudness_preset=null）。
pub fn config_source_ok(path: &Path) -> bool {
    let Ok(txt) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
        return false;
    };
    v.get("_app").and_then(|x| x.as_str()) == Some(CONFIG_APP)
        && v.get("_config_schema").and_then(|x| x.as_u64()) == Some(CONFIG_SCHEMA as u64)
}

pub fn load_config(path: &Path) -> AppConfig {
    if let Ok(txt) = fs::read_to_string(path) {
        if let Ok(cfg) = serde_json::from_str::<AppConfig>(&txt) {
            return cfg;
        }
    }
    AppConfig::default()
}

pub fn save_config(path: &Path, cfg: &AppConfig) -> anyhow::Result<()> {
    let mut root = if let Ok(txt) = fs::read_to_string(path) {
        serde_json::from_str::<serde_json::Value>(&txt).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if let serde_json::Value::Object(ref mut map) = root {
        map.insert("hotkeys".into(), serde_json::to_value(&cfg.hotkeys)?);
        map.insert("pre_roll_ms".into(), serde_json::json!(cfg.pre_roll_ms));
        map.insert("post_roll_ms".into(), serde_json::json!(cfg.post_roll_ms));
        map.insert("target_rms_dbfs".into(), serde_json::json!(cfg.target_rms_dbfs));
        map.insert("peak_ceiling_dbfs".into(), serde_json::json!(cfg.peak_ceiling_dbfs));
        map.insert("wechat_adapt".into(), serde_json::json!(cfg.wechat_adapt));
        map.insert("adapt_lowpass_hz".into(), serde_json::json!(cfg.adapt_lowpass_hz));
        map.insert("adapt_highpass_hz".into(), serde_json::json!(cfg.adapt_highpass_hz));
        map.insert("adapt_transition_hz".into(), serde_json::json!(cfg.adapt_transition_hz));
        map.insert("adapt_dir".into(), serde_json::json!(cfg.adapt_dir));
        map.insert("min_pack_seconds".into(), serde_json::json!(cfg.min_pack_seconds));
        map.insert("auto_enter_pack_mode".into(), serde_json::json!(cfg.auto_enter_pack_mode));
        map.insert("auto_fix_cable_format".into(), serde_json::json!(cfg.auto_fix_cable_format));
        map.insert("cable_rate".into(), serde_json::json!(cfg.cable_rate));
        map.insert("cable_bits".into(), serde_json::json!(cfg.cable_bits));
        map.insert("packs_dir".into(), serde_json::json!(cfg.packs_dir));
        map.insert("play_done_beep".into(), serde_json::json!(cfg.play_done_beep));
        map.insert("play_done_toast".into(), serde_json::json!(cfg.play_done_toast));
        map.insert("auto_return_real_mic".into(), serde_json::json!(cfg.auto_return_real_mic));
        map.insert("monitor_during_play".into(), serde_json::json!(cfg.monitor_during_play));
        map.insert("ai_device".into(), serde_json::json!(cfg.ai_device));
        map.insert("loudness_preset".into(), serde_json::to_value(&cfg.loudness_preset)?);
        map.insert("_app".into(), serde_json::json!(CONFIG_APP));
        map.insert("_config_schema".into(), serde_json::json!(CONFIG_SCHEMA));
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&root)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_state(path: &Path) -> AppStatePersist {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(path: &Path, st: &AppStatePersist) {
    if let Ok(json) = serde_json::to_string_pretty(st) {
        let _ = fs::write(path, json);
    }
}
