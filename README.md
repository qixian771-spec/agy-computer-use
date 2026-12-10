# Dynamic Island Computer Use

**English** | [简体中文](./README.zh-CN.md)

A computer-use plugin for **Google Antigravity** (macOS, Windows, Linux). It lets the agent open websites and apps in a separate background window and click, type, scroll and read the screen there, without taking over your mouse or your own browser tabs. On a MacBook, progress shows in a Dynamic Island at the top of the screen, and logins are handed back to you.

The plugin is a set of tools; the thinking is done by whatever model Antigravity is using.

## Install

```bash
agy plugin install https://github.com/qixian771-spec/agy-computer-use
```

Or run `/plugin` inside an Antigravity CLI session. On first start the plugin creates its own Python environment in Antigravity's plugin data folder and installs what it needs.

macOS installer packages (`.pkg`, Apple Silicon and Intel) are built by GitHub Actions and attached to the [Releases](https://github.com/qixian771-spec/agy-computer-use/releases) page whenever a `v*` tag is pushed.

**Requirements**
- Python **3.10+** and Node.js 18+ (Node ships with Antigravity)
- Google Chrome or Microsoft Edge, for background browser windows
- macOS: Accessibility and Screen Recording permission, for desktop and native window capture

## How the agent uses it

1. `computer_open_silent` opens a URL or app in its own background window and binds to it.
2. Every action returns a screenshot plus a numbered list of controls:
   ```text
   Controls (pass element_index=N to click or type; ...):
   [1] input:search "Search" @(480,120) focused
   [2] button "Log in" @(812,96)
   ```
3. The agent acts by number (`computer_click(element_index=2)`). In browser windows the control is located again on the page right before the click, so it still lands after scrolling or layout changes; if it has disappeared, the agent is told to take a new screenshot instead of clicking blindly.
4. When a page asks for a login, QR code, SMS code, OAuth consent or CAPTCHA, the agent calls `computer_wait_for_user_auth`: the window is shown to you, you finish the step, and the agent continues in the background.

## Tools (16)

| Group | Tools |
| --- | --- |
| Windows | `computer_open_silent`, `computer_list_windows`, `computer_bind_window`, `computer_watch_window` |
| Actions | `computer_click`, `computer_type`, `computer_key`, `computer_scroll`, `computer_drag`, `computer_move`, `computer_batch` |
| Screen | `computer_screenshot`, `computer_wait`, `computer_screen_info` |
| You in the loop | `computer_wait_for_user_auth` |
| Plugin | `computer_check_update` |

Coordinates are 0–1000 relative to the screenshot. `computer_open` from older versions still works as an alias of `computer_open_silent`.

## What's new in v4

- MCP server rebuilt on the official MCP Python SDK; supports both the classic handshake and the 2026-07-28 handshake-free protocol.
- Numbered control list under every screenshot (role, label, value, checked/disabled/focused state).
- Browser controls are found by page structure at action time instead of by stale coordinates.
- Clearer tool descriptions and error messages that say what to do next; `computer_batch` stops at the first failing step and names it.
- A wrong `window_id` is now an error instead of silently acting on the whole desktop.
- Removed the old standalone GPT-4o "autonomous agent" mode; the plugin is driven by Antigravity's own model.
- The repository no longer contains a bundled Python runtime, `.pyc` caches or a browser profile. The background browser profile is created locally on your machine (`~/.gemini/agy-computer-use/silent-browser-profile`) and is ignored by git.

## Development

```bash
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt
xvfb-run -a .venv/bin/python tests/verify_all.py   # Linux; on macOS/Windows run without xvfb-run
```

Project layout: `mcp_server.py` (tools and MCP server), `core/` (desktop engine, window manager, CDP browser, HUD bridge, updater), `native/macos/agy_hud.swift` (Dynamic Island), `scripts/mcp_launcher.mjs` (plugin entry point), `skills/computer-use/SKILL.md` (agent guide).

## License

[MIT](./LICENSE)
