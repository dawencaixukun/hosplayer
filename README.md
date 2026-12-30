# hosplayer

Windows 下的微信语音包替换工具：把语音包经 VB-Cable 虚拟声卡推进微信麦克风，按热键即播，不改微信。

桌面端：Tauri 2 + Rust（`tauri-app/`）。

## 能做什么

- 热键即播语音包，浮窗看状态，随时切回真麦
- 导入 WAV/MP3、波形剪辑、微信适配（默认开）
- 人声提取（Kim_Vocal）与去回响（UVR）——模型按需下载
- ZIP 批量导入，逐条报成功/失败
- 响度五档可调，峰值封顶防破音

## 跑起来

```bash
cd tauri-app
npm install
npm run tauri dev      # 开发运行
npm run tauri build    # 打包 exe
```

> 打包必须走 `npm run tauri build`（或 `cargo build --release --features tauri/custom-protocol`）。直接 `cargo build --release` 少了 custom-protocol 特性，出来的是开发模式窗口，会去连 `localhost:1420` 报拒绝连接。

前置：Windows 10/11 x64 + 已装 VB-Cable 虚拟声卡（有 `CABLE Input` / `CABLE Output` 两个端点）+ Rust 工具链 + Node 20+。

首次运行若没有 `config.json`，复制一份 `config.example.json` 改名即可。

## 热键（默认，设置里可改）

| 热键 | 动作 |
|---|---|
| F8 | 按一下播放当前语音包 |
| Alt+1 … 9 | 选第 N 个语音包 |
| Alt+[ / Alt+] | 上一个 / 下一个 |
| F7 | 本地试听（不经 CABLE） |
| F9 | 进入 / 退出语音包模式 |
| F10 | 退出程序 |

## 目录

```
tauri-app/            桌面端：src/ 前端，src-tauri/ Rust 后端
tools/vad_eval/       Silero VAD 实测脚本
hossplayer-design/    设计 token
ACCEPTANCE.md         验收记录
```

## 仓库内容

- 源码：`tauri-app/`（Tauri 2 + Rust，前端 + 后端）
- `models/`：模型权重（Git LFS 存放，克隆前需 `git lfs install`），见下表
- 根目录 `onnxruntime.dll` / `DirectML.dll` / `onnxruntime_providers_shared.dll`：推理运行库
- `tools/vad_eval/`、`hossplayer-design/`、`ACCEPTANCE.md`

模型一览（`models/`）：

| 文件 | 大小 | 用途 |
|---|---|---|
| `Kim_Vocal_2.onnx` | 约 64MB | 人声提取 |
| `UVR-DeEcho-DeReverb.onnx` | 约 213MB | 去回响 |

源码仓库只放源码：exe 走 [Releases](https://github.com/dawencaixukun/hosplayer/releases)，APK 还没完善、暂不发布。

语音包（`packs/`、`adapted/`）不上传。

## 注意

- 微信里麦克风要选「默认设备」，否则语音包模式不生效
- 只在 Windows 实测；其它格式先转 WAV
