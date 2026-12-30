//! 通用模型外置下载：模型不进安装包，用户在设置页按需下载到 models/。
//! 数据源：官方源（内置、不可删，只给重置）+ 用户自定义备源（可增删）。
//! 下载按「官方源 → 备源顺序」回退；落地前过大小 + SHA256 校验，不过拒用。
//! 注意：官方源的真实托管地址需要项目方提供仓库/网盘地址后填入 ModelDef.official_url，
//! 未配置时官方源只显示不出力，下载会直接走自定义备源（错误信息有说明，不静默假装成功）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct ModelDef {
    pub id: &'static str,
    pub name: &'static str,
    pub file: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
    pub official_url: &'static str,
}

/// 与 models/ 目录里现有文件的实际大小/哈希对齐（2026-12-30 本机实测）。
pub const MODEL_DEFS: &[ModelDef] = &[
    ModelDef {
        id: "kim_vocal",
        name: "Kim_Vocal_2 人声提取模型",
        file: "Kim_Vocal_2.onnx",
        size_bytes: 66759214,
        sha256: "ce74ef3b6a6024ce44211a07be9cf8bc6d87728cc852a68ab34eb8e58cde9c8b",
        official_url: "",
    },
    ModelDef {
        id: "uvr_dereverb",
        name: "UVR 去回响模型",
        file: "UVR-DeEcho-DeReverb.onnx",
        size_bytes: 223237150,
        sha256: "ee0398092f2f557c021d10f78618345372fbb441c13fda876136a1e9f913540f",
        official_url: "",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDto {
    pub label: String,
    /// 官方源为内置发布地址占位说明；自定义源是 URL 前缀（下载时拼文件名）。
    pub url: String,
    pub is_official: bool,
    pub deletable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDto {
    pub id: String,
    pub name: String,
    pub file: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub ready: bool,
    pub downloading: bool,
    pub current_source: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SourcesFile {
    custom: Vec<String>,
}

fn sources_path(data_root: &Path) -> PathBuf {
    data_root.join("model_sources.json")
}

pub fn load_custom_sources(data_root: &Path) -> Vec<String> {
    fs::read_to_string(sources_path(data_root))
        .ok()
        .and_then(|s| serde_json::from_str::<SourcesFile>(&s).ok())
        .map(|f| f.custom)
        .unwrap_or_default()
}

pub fn save_custom_sources(data_root: &Path, custom: &[String]) -> Result<(), String> {
    let txt = serde_json::to_string_pretty(&SourcesFile { custom: custom.to_vec() })
        .map_err(|e| e.to_string())?;
    fs::write(sources_path(data_root), txt).map_err(|e| format!("保存下载来源失败：{e}"))
}

pub fn list_sources(data_root: &Path) -> Vec<SourceDto> {
    let mut out = vec![SourceDto {
        label: "官方源".into(),
        url: "官方发布源（不可删）".into(),
        is_official: true,
        deletable: false,
    }];
    for (i, u) in load_custom_sources(data_root).iter().enumerate() {
        out.push(SourceDto {
            label: format!("自定义备源 {}", i + 1),
            url: u.clone(),
            is_official: false,
            deletable: true,
        });
    }
    out
}

pub fn model_path(data_root: &Path, def: &ModelDef) -> PathBuf {
    data_root.join("models").join(def.file)
}

/// 就绪判定（廉价版）：文件存在且大小与登记值一致。哈希在下载落地时已验过，
/// 不每次快照都算 223MB 的哈希。手动往 models/ 扔错文件、大小不一致会判未就绪。
pub fn model_ready(data_root: &Path, def: &ModelDef) -> bool {
    let p = model_path(data_root, def);
    fs::metadata(&p).map(|m| m.is_file() && m.len() == def.size_bytes).unwrap_or(false)
}

pub fn sha256_of_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn verify_file(path: &Path, def: &ModelDef) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("文件不存在：{e}"))?;
    if def.size_bytes > 0 && meta.len() != def.size_bytes {
        return Err(format!("大小不对（期望 {}，实际 {} 字节）", def.size_bytes, meta.len()));
    }
    if !def.sha256.is_empty() {
        let got = sha256_of_file(path)?;
        if got != def.sha256 {
            return Err("哈希校验未通过，已拒用".into());
        }
    }
    Ok(())
}

fn run_curl(url: &str, dst: &Path) -> Result<(), String> {
    let out = Command::new("curl.exe")
        .args(["-L", "--fail", "-o"])
        .arg(dst)
        .arg(url)
        .output()
        .map_err(|e| format!("下载工具启动失败：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let tail: String = String::from_utf8_lossy(&out.stderr).chars().take(300).collect();
        Err(format!("下载失败：{tail}"))
    }
}

/// 同步下载一个模型：官方源优先，失败回退自定义备源；落地过校验才算成功。
/// 返回最终命中的源标签（供界面显示「当前源」）。
pub fn download_model(
    data_root: &Path,
    def: &ModelDef,
    custom_sources: &[String],
    mut on_source: impl FnMut(&str),
) -> Result<String, String> {
    let dir = data_root.join("models");
    fs::create_dir_all(&dir).map_err(|e| format!("创建模型目录失败：{e}"))?;
    let dst = model_path(data_root, def);
    let part = dst.with_extension("onnx.part");

    let mut attempts: Vec<(String, String)> = Vec::new();
    if !def.official_url.is_empty() {
        attempts.push(("官方源".into(), def.official_url.to_string()));
    }
    for (i, base) in custom_sources.iter().enumerate() {
        let url = format!("{}{}", base.trim_end_matches('/'), if base.ends_with('/') { "" } else { "/" });
        attempts.push((format!("自定义备源 {}", i + 1), format!("{url}{}", def.file)));
    }
    if attempts.is_empty() {
        return Err("没有任何可用的下载地址：官方源未配置，请在设置里添加自定义备源".into());
    }

    let mut last_err = String::new();
    for (label, url) in &attempts {
        on_source(label);
        let _ = fs::remove_file(&part);
        match run_curl(url, &part) {
            Ok(()) => match verify_file(&part, def) {
                Ok(()) => {
                    fs::rename(&part, &dst).map_err(|e| format!("保存模型失败：{e}"))?;
                    return Ok(label.clone());
                }
                Err(e) => {
                    last_err = format!("{label}：文件校验未通过（{e}）");
                    let _ = fs::remove_file(&part);
                }
            },
            Err(e) => last_err = format!("{label}：{e}"),
        }
    }
    Err(format!("所有下载源都失败了。最后错误：{last_err}"))
}

pub fn build_models_snapshot(
    data_root: &Path,
    downloading: &std::collections::HashSet<String>,
    current_source: &BTreeMap<String, String>,
    errors: &BTreeMap<String, String>,
) -> Vec<ModelDto> {
    MODEL_DEFS
        .iter()
        .map(|def| ModelDto {
            id: def.id.into(),
            name: def.name.into(),
            file: def.file.into(),
            size_bytes: def.size_bytes,
            sha256: def.sha256.into(),
            ready: model_ready(data_root, def),
            downloading: downloading.contains(def.id),
            current_source: current_source.get(def.id).cloned(),
            error: errors.get(def.id).cloned(),
        })
        .collect()
}
