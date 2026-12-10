# Dynamic Island Computer Use（灵动岛电脑操控）

[English](./README.md) | **简体中文**

给 **Google Antigravity（反重力）** 用的电脑操控插件，支持 macOS、Windows、Linux。它让 AI 在一个单独的后台窗口里打开网页和应用，并在里面点击、输入、滚动、看屏幕，不会抢你的鼠标，也不会动你自己开着的浏览器标签页。在 MacBook 上，进度会显示在屏幕顶部的灵动岛里；遇到登录会交还给你来完成。

插件本身只是一组工具，思考和决策由 Antigravity 当前使用的模型来做。

## 安装

```bash
agy plugin install https://github.com/qixian771-spec/agy-computer-use
```

也可以在 Antigravity CLI 里输入 `/plugin` 安装。第一次启动时，插件会在 Antigravity 的插件数据目录里自建一个 Python 环境并装好依赖。

macOS 安装包（`.pkg`，分 Apple 芯片和 Intel 两种）由 GitHub Actions 自动构建：每推送一个 `v*` 标签，就会发布到本仓库的 [Releases](https://github.com/qixian771-spec/agy-computer-use/releases) 页面。

**环境要求**
- Python **3.10 及以上**，Node.js 18 及以上（Antigravity 自带 Node）
- Google Chrome 或 Microsoft Edge（用于后台浏览器窗口）
- macOS 需要授予「辅助功能」和「屏幕录制」权限（用于桌面和原生窗口截图）

## AI 怎么用它

1. 用 `computer_open_silent` 在单独的后台窗口里打开网址或应用，并自动绑定这个窗口。
2. 每次操作后都会返回一张截图，外加一份带编号的控件列表：
   ```text
   Controls (pass element_index=N to click or type; ...):
   [1] input:search "Search" @(480,120) focused
   [2] button "Log in" @(812,96)
   ```
3. AI 按编号操作，比如 `computer_click(element_index=2)`。在浏览器窗口里，点击前会按页面结构重新找到这个控件的当前位置，所以页面滚动或排版变化后也能点准；如果控件已经不在了，AI 会被告知重新截图，而不是盲点旧坐标。
4. 页面要求登录、扫码、短信验证码、OAuth 授权或人机验证时，AI 会调用 `computer_wait_for_user_auth`：窗口弹到你面前，你完成后它自动缩回后台，AI 接着干活。

## 工具一览（16 个）

| 分类 | 工具 |
| --- | --- |
| 窗口 | `computer_open_silent`、`computer_list_windows`、`computer_bind_window`、`computer_watch_window` |
| 操作 | `computer_click`、`computer_type`、`computer_key`、`computer_scroll`、`computer_drag`、`computer_move`、`computer_batch` |
| 屏幕 | `computer_screenshot`、`computer_wait`、`computer_screen_info` |
| 交给你 | `computer_wait_for_user_auth` |
| 插件 | `computer_check_update` |

坐标统一是相对截图的 0–1000。旧版本的 `computer_open` 仍然可以调用，等同于 `computer_open_silent`。

## v4 更新内容

- MCP 服务改用官方 MCP Python SDK，同时支持传统握手和 2026-07-28 免握手协议。
- 每张截图下面附带编号控件列表（类型、名称、当前值，以及勾选/禁用/聚焦状态）。
- 浏览器里按页面结构定位控件，动作发生时再取位置，不再依赖过时坐标。
- 工具说明和报错重写得更清楚，报错会告诉 AI 下一步该怎么做；`computer_batch` 遇到失败的步骤会停下并指出是第几步。
- 传错 `window_id` 现在会报错，不会再悄悄对整个桌面操作。
- 删除了旧的独立 GPT-4o「自主代理」模式，插件完全由 Antigravity 自己的模型驱动。
- 仓库里不再包含打包的 Python 运行时、`.pyc` 缓存和浏览器资料目录。后台浏览器的资料目录只在你本机生成（`~/.gemini/agy-computer-use/silent-browser-profile`），并已加入 git 忽略列表。

## 开发

```bash
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
xvfb-run -a .venv/bin/python tests/verify_all.py   # Linux；macOS/Windows 直接运行，不需要 xvfb-run
```

目录结构：`mcp_server.py`（工具和 MCP 服务）、`core/`（桌面引擎、窗口管理、CDP 浏览器、灵动岛桥接、更新检查）、`native/macos/agy_hud.swift`（灵动岛）、`scripts/mcp_launcher.mjs`（插件入口）、`skills/computer-use/SKILL.md`（给 AI 的使用说明）。

## 许可证

[MIT](./LICENSE)
