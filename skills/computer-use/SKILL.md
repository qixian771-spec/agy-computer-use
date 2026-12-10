---
name: computer-use
description: Control the user's computer from Antigravity (macOS, Windows, Linux) — open websites and apps in a background window, click, type, scroll and read the screen, and hand logins back to the user. Use whenever the user asks to operate a website or desktop app, look at an open window, or watch automation live (e.g. "帮我在后台打开 B 站看看热门", "open GitHub and check my notifications").
---

# Dynamic Island Computer Use (v4)

The `desktop` MCP server gives you 16 `computer_*` tools. Work like this:

## 1. Open in the background
- Websites: `computer_open_silent(target="https://...")`. The page opens in its own browser window in the background; the user's mouse, keyboard and own tabs are untouched.
- Apps or windows that are already open: `computer_list_windows`, then `computer_bind_window(target_window="...")`.
- Every action returns a screenshot and a numbered control list, e.g.
  `[3] input:text "Search" @(480,120)` or `[7] button "Log in" @(812,96) disabled`.

## 2. Act on controls by number
- Prefer `computer_click(element_index=3)` and `computer_type(text="...", element_index=3)` over raw coordinates. In browser windows the control is found again on the page right before acting, so it still works after scrolling.
- If a tool says the control is gone, call `computer_screenshot` and use the new numbers.
- Fall back to `x`/`y` (0–1000 relative to the screenshot) only for things the list does not show, such as canvas content or images.
- Put predictable steps in one `computer_batch` (e.g. click, type with `press_enter`, wait). It stops at the first failing step and says which one.

## 3. Logins and verification belong to the user
- When a screenshot says the page asks for login or verification, or you see a login form, QR code, SMS/2FA prompt, OAuth consent or CAPTCHA: never type passwords and never solve verification yourself.
- Call `computer_wait_for_user_auth(title="请扫码登录 B 站", reason="扫码后点灵动岛上的「我已完成」")`. The window is shown to the user; you get a new screenshot once they are done.

## 4. Watching and updates
- "切出来给我看看" / "let me watch": `computer_watch_window(watch=true)`; `watch=false` to continue in the background.
- `computer_check_update` checks for a newer plugin version. Only pass `auto_upgrade=true` when the user asked to upgrade.
- If clicks land in the wrong place, `computer_screen_info` shows monitors and scaling.
