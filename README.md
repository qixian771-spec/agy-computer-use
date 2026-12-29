# ⚡ AGY Computer Use v5.0（纯 Rust 单二进制毫秒内核 + 10 路 Tokio 并行 + 原生灵动岛）

专为 **Google Antigravity (AGY)** 与标准 MCP 客户端打造的 **纯 Rust 单二进制 Skydive 级毫秒桌面引擎**——彻底告别 Python 解释器、虚拟环境与多子进程管道，将 **MCP stdio 服务端、10 路并行引擎、流水线 CDP、FlashCUA RIL、跨平台 PAL 与 MacBook 灵动岛 HUD** 全部编译进**单一自包含原生二进制 (`agy-computer-use`)**！

---

## 🚀 v5.0 核心进化亮点

1. **🦀 纯 Rust 单二进制架构（ZERO Python / ZERO Swift Runtime）**
   - `cargo build --release` 仅生成一个自包含原生可执行文件 `agy-computer-use`，内置 `serve`、`install`、`doctor`、`bench`、`hud` 全套子命令，冷启动 `<10ms`，无 venv、无依赖冲突、无跨进程 JSON 管道序列化损耗。
2. **⚡ 进程内 Objective-C C-FFI 毫秒内核（macOS PAL）**
   - **ScreenCaptureKit 12 路事件驱动 GPU 热帧缓冲**：通过静态链接 C-FFI 在进程内 `<0.001ms` 调度，单窗口带 0..1000 刻度尺 + 硬件 ImageIO JPEG 编码低至 **<5ms**；支持 **<0.3ms 像素哈希变化门控跳过 (`if_changed`)**、**Retina ROI 局部放大 (`crop`)** 与 `NSCondition` 零轮询 `wait_change`。
   - **零盲等 Smart-Settle**：废除写死的 `sleep`，操作后监听实机像素瓦片或 CDP DOM 哈希变化，画面一动毫秒级早退返回。
3. **🧠 原生 Mac 软件无感直控（`AXUIElement` + Apple 神经网络引擎 Vision OCR）**
   - 自动激活 `AXManualAccessibility` / `AXEnhancedUserInterface` 解锁 Electron / Chromium / AppKit / SwiftUI 语义树，通过 **`AXPress` / `AXSetValue`** 实现零抢焦点真后台操控。
   - 面对微信（Qt）/ 自绘 Canvas 等传统 AX 空白软件，自动触发 **Apple Neural Engine Vision OCR（Revision 2 + 帧哈希缓存 + 异步预热）**，中英文按钮与联系人直接变身为 `@e1..@e55` 语义控件；顽固控件支持 `stealth_focus=True`（35ms 微脉冲精准触发并自动复位光标与焦点）。
4. **🔀 真·Tokio 全异步并发（16 路 MCP + 10 路并行泳道 + Pipelined CDP）**
   - MCP stdio 服务端基于 `tokio` 异步逐行读取，所有 `tools/call` 均 `tokio::spawn`（Semaphore 并发上限 16）+ 互斥 stdout 写入，彻底消除队头阻塞，完整兼容 MCP `2024-11-05` ~ `2026-07-28`。
   - 纯 Rust `tokio-tungstenite` 流水线 CDP 客户端支持指令突发（`mouseMoved+mousePressed+mouseReleased`）、单次往返 JS DOM 探针与零重编码原生 JPEG；`computer_parallel` 通过 `JoinSet` 与每泳道独立异步锁实现真 10 路并行静默操控。
5. **⚡ FlashCUA 极简连招 DSL (`computer_run`) + 零图语义快车道 (`computer_snapshot`)**
   - 用一句 `open "https://bilibili.com"; fill "搜索" "AI" enter; wait_for "综合" 2500` 替代多轮大图往返；支持 `observe="auto" | "ax" | "image" | "roi" | "none"` 按需返回语义树、局部放大图或全图。
6. **🏝️ 同二进制 MacBook 灵动岛 HUD + 屏幕指引标注 (`computer_annotate`) + 双击 `Esc` 急停**
   - 由同一二进制以 `agy-computer-use hud` 拉起，平时彻底休眠 **0.0% CPU**；实时展示毫秒延迟与并发泳道数（`⚡ 10路并行`），支持点击穿透高亮指引标注、登录/二维码/验证码琥珀色交接卡片与 **双击 `Esc` `<5ms` 紧急急停**。
7. **🌍 跨平台抽象层 (`PlatformBackend`)**
   - 原生支持 **macOS**（ScreenCaptureKit + AXUIElement + Vision OCR + Dynamic Island）、**Windows**（Win32 `PrintWindow` / `PostMessageW` / `WM_CHAR`）与 **Linux**（X11 SHM）。

---

## 📦 快速安装与使用

### macOS 一键构建安装（零 Python）

```bash
./install_mac.command
```

或手动通过 Cargo 构建并安装：

```bash
cargo build --release
./target/release/agy-computer-use install
```

安装器会将单一二进制部署至 `~/.gemini/agy-computer-use/bin/agy-computer-use`，自动同步全局 Skill（`SKILL.md`），并安全合并 `computer-use` MCP 配置到 `~/.gemini/config/mcp_config.json`、`~/.gemini/antigravity/mcp_config.json`（及 CLI 配置），配置为直接运行 `"command": "~/.gemini/agy-computer-use/bin/agy-computer-use", "args": ["serve"]`。

### CLI 子命令

| 命令 | 说明 |
| --- | --- |
| `agy-computer-use serve` | 启动异步 MCP stdio JSON-RPC 2.0 服务端（默认命令） |
| `agy-computer-use install [--skip-doctor]` | 部署单二进制、同步 `SKILL.md` 并写入 Antigravity MCP 配置 |
| `agy-computer-use doctor` | 检查 macOS 屏幕录制 / 辅助功能权限、显示器与窗口枚举 |
| `agy-computer-use bench` | 运行实机基准测试（冷启动、窗口列表、热抓帧、10 路并行、AX+OCR） |
| `agy-computer-use hud [--demo]` | 启动内置 MacBook 灵动岛 HUD 与屏幕指引标注守护进程 |

---

## 🛠️ 22 个 MCP 工具一览

- **语义与极速编排**：`computer_snapshot`、`computer_run`、`computer_parallel`、`computer_batch`
- **静默打开与会话/窗口管理**：`computer_open_silent`、`computer_open`、`computer_list_windows`、`computer_bind_window`、`computer_watch_window`、`computer_sessions`、`computer_tabs`
- **精准交互操控**：`computer_click`、`computer_type`、`computer_key`、`computer_scroll`、`computer_drag`、`computer_move`
- **视觉观测与等待**：`computer_screenshot`、`computer_wait`、`computer_screen_info`
- **人机协作与指引**：`computer_annotate`、`computer_wait_for_user_auth`
