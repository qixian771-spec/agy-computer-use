# 🏝️ Dynamic Island Computer Use (`qixian-computer-use` v3.3)

**Silent background browser & desktop automation with a live 60fps MacBook Dynamic Island HUD, dedicated AI cursor, one-click login/QR handoff, and automatic OTA update notifications.**

Built by **[QIXIAN (`@qixian772`)](https://github.com/qixian772)** for **Google Antigravity** (macOS, Windows & Linux).

---

## ⚡ One-Click Install as an Antigravity Plugin

Install directly into the Antigravity App & Antigravity CLI from GitHub:

```bash
agy plugin install https://github.com/qixian772/agy-computer-use
```

Or inside an interactive Antigravity CLI session:

```text
/plugin
```

*(Prefer a zero-terminal macOS GUI installer? Download **`AGY-Computer-Use-Mac-AppleSilicon.pkg`** for M1/M2/M3/M4 Macs or **`AGY-Computer-Use-Mac-Intel.pkg`** for Intel Macs from [GitHub Releases](https://github.com/qixian772/agy-computer-use/releases/latest).)*

---

## ✨ Key Capabilities

1. **🏝️ Hardware-Fused MacBook Dynamic Island (`native/macos/agy_hud.swift`)**
   - Automatically detects MacBook notch geometry (`safeAreaInsets` + concave top ears; floats gracefully at top-center on external displays & Intel Macs).
   - **0% CPU & 100% invisible** inside the notch when idle; expands with **60fps 2nd-order spring physics** and a **5-bar gradient waveform** whenever the agent opens pages, clicks UI elements, types text, or scrolls.
   - Hover the Dynamic Island anytime to reveal quick controls (**Watch Window / Hide to Background / Take Over / Stop**).
2. **🔇 Zero Physical Mouse Stealing (`silent_window` + CDP)**
   - Launches isolated Chrome/Edge background sessions via WebSocket CDP (`--disable-backgrounding-occluded-windows`) or binds to background OS windows—your physical cursor and active workspace stay untouched.
   - Toggle `computer_watch_window(watch=True)` anytime to watch a **dedicated 60fps AI cursor with click ripples** on the real window.
3. **🔐 Instant Login / QR / OAuth / System Permission Handoff (`computer_wait_for_user_auth`)**
   - Automatically detects login gates, QR scan modals, 2FA prompts, CAPTCHAs, and macOS Accessibility / Screen Recording permission prompts.
   - Glows amber-gold on the Dynamic Island, brings the real window forward for you to complete login/verification, and **automatically tucks the window back into silent background** the moment you finish!
4. **🚀 Smart Version Update Prompt & 1-Click Silent OTA Upgrade (`core/updater.py`)**
   - Checks GitHub Releases & `plugin.json` asynchronously in the background (`0ms` startup delay; supports flexible SemVer like `1.1.1` vs `2.1`).
   - Automatically expands a violet-cyan Dynamic Island update card with **「⚡ 一键无感升级」** (1-click architecture-matched in-place upgrade), **「查看更新」**, and **「稍后提醒」** (12h snooze).

---

## 🧰 Included Plugin Components

- **Skill (`/computer-use`)**: Progressive-disclosure automation protocol (`skills/computer-use/SKILL.md`).
- **MCP Server (`desktop` — 17 Tools)**:
  - **Silent Window & Browser**: `computer_open_silent`, `computer_list_windows`, `computer_bind_window`, `computer_watch_window`, `computer_get_window_elements`, `computer_set_mode`
  - **Human Auth Handoff & Auto-Update**: `computer_wait_for_user_auth`, `computer_check_update`
  - **High-Speed Actions**: `computer_batch`, `computer_screenshot`, `computer_click`, `computer_move`, `computer_drag`, `computer_scroll`, `computer_type`, `computer_key`, `computer_wait`, `computer_open`, `computer_screen_info`

---

## 📋 Prerequisites

- **Node.js 18+** (bundled with Antigravity) & **Python 3.9+** (isolated runtime auto-bootstraps inside `${PLUGIN_DATA}/venv` on first launch).
- **Google Chrome** or **Microsoft Edge** (for silent background CDP web sessions).
- **macOS Permissions** *(prompted automatically via Dynamic Island when needed)*: Accessibility & Screen Recording for full-desktop / native window capture.

---

## 🇨🇳 中文快速说明

- **一键安装**：M1/M2/M3/M4 芯片推荐下载 [Releases](https://github.com/qixian772/agy-computer-use/releases/latest) 中的 **`AGY-Computer-Use-Mac-AppleSilicon.pkg`** 双击安装（纯原生 `arm64`）；Intel Mac 下载 **`AGY-Computer-Use-Mac-Intel.pkg`**；或终端运行 `agy plugin install https://github.com/qixian772/agy-computer-use`。
- **自动更新提醒**：以后只要 GitHub 仓库发布新版本（例如本地 `1.1.1`，仓库更新到 `2.1`），MacBook 顶部灵动岛会自动泛起紫青流光提示并附带 **「⚡ 一键无感升级」** 按钮，点一下即可后台无感更新，无需重装！
- **日常使用**：直接用自然语言对 Antigravity 说 *「帮我后台静默打开 B 站看看热门视频」*（或输入 `/computer-use`），顶部 **MacBook 灵动岛** 会自动伸展播报进度；遇到需要扫码登录时灵动岛会泛起琥珀金流光弹出窗口，扫完码自动缩回后台继续干活！

---

## 📄 License

[MIT](./LICENSE) © 2026 [QIXIAN (`qixian772`)](https://github.com/qixian772)
