---
name: computer-use
description: Skydive-class millisecond pure-Rust native desktop & 10-way parallel silent browser/window automation for Antigravity (single binary, macOS ScreenCaptureKit <5ms + AXUIElement/Vision OCR + MacBook Dynamic Island HUD + Guide Annotations + Windows/Linux). Use whenever the user asks to control their computer, open websites or Mac apps (WeChat, Finder, System Settings, Bilibili, Douyin, Xiaohongshu, GitHub), run parallel web/app tasks, highlight UI elements, or inspect open windows.
---

# AGY Computer Use v5.0 (Pure Rust Single-Binary Millisecond Kernel + 10-Way Parallel)

You have native access to the **`computer-use`** MCP server (**22 tools** served by a single zero-Python, zero-Swift-runtime Rust binary `agy-computer-use` with statically linked in-process **`ScreenCaptureKit` + `AXUIElement` + Apple Neural Engine Vision OCR**, **Tokio async pipelined CDP**, **10-Way Parallel Session Pool**, and an in-process **MacBook Dynamic Island HUD**). Follow this protocol for millisecond Skydive-grade execution:

## 1. Structured-First Fast Path (Stop Sending Redundant Screenshots!)
- **Inspect UI in ~10ms with ZERO image tokens**: Call `computer_snapshot()` on the bound window to get compact `@e1..@e55` interactive elements (works on Chromium CDP DOM, native macOS `AXUIElement`, WeChat/Qt/Electron via automatic Apple Neural Engine Vision OCR, and Windows/Linux controls).
- **Click & Type Semantically**: Prefer `computer_click(target="发送")` / `computer_click(target="@e12")` and `computer_type(target="搜索", text="...", press_enter=True)` with `observe="ax"` (fast structured refresh), `observe="roi"` (crisp Retina zoom around target), or `observe="none"` (zero-overhead burst).
- **Use Screenshots Only When Visual Layout Matters**: `computer_screenshot` runs in **<5ms** on macOS via in-process hot `ScreenCaptureKit` (or zero-reencode CDP JPEG). Use `crop=[x1, y1, x2, y2]` for Retina ROI zoom or `if_changed=True` (<0.3ms unchanged skip).

## 2. One-Shot FlashCUA-Style RIL Combos (`computer_run`)
Chain multi-step actions in ONE local millisecond call instead of multi-turn back-and-forth:
```text
open "https://www.bilibili.com"
fill "搜索" "AI 短视频" clear enter
wait_for "综合排序" 2500
scroll down 5
```
- Supports `open`, `bind`, `click @e5` / `click "标签"` / `click 510,145`, `dclick`, `rclick`, `fill`, `type`, `key`, `scroll`, `drag`, `move`, `wait_for`, `wait_change`, `sleep`, `annotate`, `clear_annotations`.
- Append `stealth` (or pass `stealth_focus=True`) ONLY for stubborn custom-canvas Mac apps (like WeChat/Qt) that reject background events — it performs a ~35ms micro-tap and restores cursor + focus automatically.

## 3. True 10-Way Parallel Execution (`computer_parallel` & `session_id`)
- Need to open/check/operate up to **10 websites or apps simultaneously**? Call **`computer_parallel(tasks=[...], max_concurrency=10)`**! Each task spawns its own isolated CDP browser lane (<60ms) or binds a native app window and executes concurrently on Tokio with per-lane locks.
- Or pass distinct `session_id` values (`"lane-1"`..`"lane-10"`) across parallel tool calls — the Tokio MCP server dispatches up to **16 concurrent `tools/call` tasks** with zero head-of-line blocking! Clean up extra lanes with `computer_sessions(action="close_all")`.

## 4. Login / QR Scan / CAPTCHA Handoff (`computer_wait_for_user_auth`)
- **NEVER** solve CAPTCHAs, guess passwords, or bypass verification!
- Immediately call `computer_wait_for_user_auth(title="...", reason="...")` — the MacBook Dynamic Island glows amber, pops out the real window, and auto-tucks back into silent background once the user finishes!

## 5. Skydive Guide Mode (`computer_annotate`) & Instant Safety
- When the user just wants you to **point out where to click without touching their mouse**, call `computer_annotate(items=[{"x": 510, "y": 145, "label": "点这里设置", "color": "cyan"}])` (<5ms click-through glowing overlay!).
- The user can **Double-Tap `Esc`** anytime (or click Stop on the Dynamic Island) for `<5ms` emergency stop (0.0% idle CPU when inactive).
