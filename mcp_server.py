#!/usr/bin/env python3
"""Dynamic Island Computer Use — MCP stdio server (v4).

Built on the official MCP Python SDK (``mcp`` 2.x). The SDK serves both the
classic handshake protocol versions and the stateless 2026-07-28 protocol on
the same stdio connection, so this works with Google Antigravity (app, IDE and
CLI) and any other MCP client.

All tool logic lives in :func:`execute_tool`, which returns plain dicts. That
keeps it easy to test without a running MCP session.
"""

from __future__ import annotations

import json
import os
import sys
import time
import traceback
from typing import Any, Dict, List, Optional

_ROOT_DIR = os.path.dirname(os.path.abspath(__file__))
if _ROOT_DIR not in sys.path:
    sys.path.insert(0, _ROOT_DIR)

from core import __version__  # noqa: E402
from core.desktop_engine import ENGINE, EmergencyStopError, ToolUsageError  # noqa: E402
from core.updater import UPDATER  # noqa: E402

SERVER_NAME = "agy-computer-use"
SERVER_VERSION = __version__

# How many detected controls to list under each screenshot.
MAX_LISTED_CONTROLS = 40

SERVER_INSTRUCTIONS = """\
Desktop and browser control for the user's computer (macOS, Windows, Linux), with a \
MacBook Dynamic Island status display.

How to work:
1. Start with computer_open_silent for a URL or an app. It opens in a separate background \
window, so the user's mouse, keyboard and own browser tabs are left alone. To work in a \
window that is already open, call computer_list_windows, then computer_bind_window.
2. Every action returns a fresh screenshot plus a numbered list of the controls on screen, \
for example `[3] input:text "Search" @(480,120)`. Prefer element_index=3 over raw x/y: \
in browser windows the element is found again on the page right before the click, so it \
still lands after scrolling or layout changes. If an index is reported as gone, take a \
new computer_screenshot and use the new numbers.
3. Coordinates are integers from 0 to 1000 relative to the screenshot: (0,0) is the \
top-left corner, (500,500) the centre, (1000,1000) the bottom-right corner.
4. Login, QR code, SMS code, OAuth consent or CAPTCHA: never type passwords or solve \
verification yourself. Call computer_wait_for_user_auth; the window is shown to the \
user, who completes the step, and you get a new screenshot when they are done.
5. Combine predictable steps (click, type, press Enter, wait) into one computer_batch call.
6. If the user wants to watch, call computer_watch_window(watch=true); set it back to \
false to continue in the background.
7. computer_check_update checks GitHub for a newer version of this plugin. Only pass \
auto_upgrade=true when the user asked to upgrade.
"""

_STOP_TRIGGERED_AT: float = 0.0
_AUTO_COOLDOWN_SECONDS: float = 8.0


# ----------------------------------------------------------------------
# Tool definitions
# ----------------------------------------------------------------------
_COORD = {"type": "number", "minimum": 0, "maximum": 1000}
_WINDOW_ID = {
    "type": "string",
    "description": "Window to act on. Defaults to the bound window from computer_open_silent / computer_bind_window.",
}
_MONITOR = {
    "type": "integer",
    "minimum": 1,
    "default": 1,
    "description": "Monitor number, only used when no window is bound.",
}
_RETURN_SHOT = {
    "type": "boolean",
    "default": True,
    "description": "Return a screenshot and control list after the action.",
}
_ELEMENT_INDEX = {
    "type": "integer",
    "minimum": 1,
    "description": "Number of a control from the list under the last screenshot. Use instead of x/y.",
}


def _tool(
    name: str,
    title: str,
    description: str,
    properties: Dict[str, Any],
    required: Optional[List[str]] = None,
    *,
    read_only: bool = False,
    destructive: bool = False,
    idempotent: bool = False,
    open_world: bool = True,
) -> Dict[str, Any]:
    schema: Dict[str, Any] = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    return {
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": schema,
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": idempotent,
            "openWorldHint": open_world,
        },
    }


TOOLS_SCHEMA: List[Dict[str, Any]] = [
    _tool(
        "computer_open_silent",
        "Open URL or app in background",
        "Open a URL in a separate background browser window, or launch a desktop app, without "
        "taking the user's mouse or focus. The new window becomes the bound window. Returns its "
        "window_id, a screenshot and the list of controls. Start here.",
        {
            "target": {
                "type": "string",
                "description": "A URL such as 'https://example.com', or an app name or path such as 'Notes' or 'notepad'.",
            },
            "watch": {
                "type": "boolean",
                "default": False,
                "description": "True shows the window in front so the user can watch.",
            },
            "return_screenshot": _RETURN_SHOT,
        },
        ["target"],
    ),
    _tool(
        "computer_wait_for_user_auth",
        "Hand login or verification to the user",
        "Use when a page or app asks for a login, QR code scan, SMS code, OAuth consent or a "
        "CAPTCHA. Shows the window to the user with a note on the Dynamic Island, waits until "
        "they finish (they press Done, or the login page goes away), puts the window back in "
        "the background and returns a new screenshot. Never enter passwords or solve "
        "verification yourself.",
        {
            "title": {
                "type": "string",
                "description": "Short headline for the user, e.g. 'Please scan the QR code to log in'.",
            },
            "reason": {
                "type": "string",
                "description": "One line telling the user what to do.",
            },
            "auto_pop_window": {
                "type": "boolean",
                "default": True,
                "description": "Bring the window to the front for the user.",
            },
            "timeout_sec": {
                "type": "number",
                "minimum": 5,
                "maximum": 600,
                "default": 180,
                "description": "How long to wait for the user, in seconds.",
            },
            "window_id": _WINDOW_ID,
        },
        open_world=False,
    ),
    _tool(
        "computer_list_windows",
        "List open windows",
        "List open windows (window_id, app, title, size) and which one is bound right now.",
        {},
        read_only=True,
        idempotent=True,
        open_world=False,
    ),
    _tool(
        "computer_bind_window",
        "Bind to a window",
        "Bind to an open window by window_id or by a word from its title or app name, so later "
        "actions go to it in the background. Pass 'desktop' to unbind and control the whole "
        "screen in the foreground (this moves the user's real mouse).",
        {
            "target_window": {
                "type": "string",
                "description": "window_id, part of the title or app name, or 'desktop' to unbind.",
            },
            "execution_mode": {
                "type": "string",
                "enum": ["silent_window", "foreground_live"],
                "default": "silent_window",
                "description": "silent_window works in the background; foreground_live uses the real mouse and keyboard.",
            },
            "return_screenshot": _RETURN_SHOT,
        },
        ["target_window"],
        idempotent=True,
        open_world=False,
    ),
    _tool(
        "computer_watch_window",
        "Show or hide the working window",
        "watch=true brings the bound window to the front so the user can watch; watch=false "
        "sends it back to the background.",
        {
            "watch": {"type": "boolean", "description": "True to show, false to hide."},
            "window_id": _WINDOW_ID,
        },
        ["watch"],
        idempotent=True,
        open_world=False,
    ),
    _tool(
        "computer_batch",
        "Run several actions at once",
        "Run 2 to 12 predictable actions in one call and get one screenshot at the end. Stops at "
        "the first step that fails and says which one. Each action is an object with 'action' "
        "set to click, type, key, scroll, move, drag, open or wait, plus that action's fields, "
        "e.g. [{\"action\":\"click\",\"element_index\":3}, {\"action\":\"type\",\"text\":\"hello\","
        "\"press_enter\":true}, {\"action\":\"wait\",\"seconds\":0.8}].",
        {
            "actions": {
                "type": "array",
                "minItems": 1,
                "maxItems": 12,
                "items": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["click", "type", "key", "scroll", "move", "drag", "open", "wait"],
                        }
                    },
                    "required": ["action"],
                },
            },
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
        ["actions"],
    ),
    _tool(
        "computer_screenshot",
        "Take a screenshot",
        "Capture the bound window (or the whole monitor when nothing is bound, or when "
        "force_desktop is true) with a 0-1000 ruler, plus the numbered list of controls.",
        {
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "force_desktop": {
                "type": "boolean",
                "default": False,
                "description": "Capture the whole monitor instead of the bound window.",
            },
            "draw_grid": {
                "type": "boolean",
                "default": True,
                "description": "Draw the 0-1000 coordinate ruler on the image.",
            },
        },
        read_only=True,
        open_world=False,
    ),
    _tool(
        "computer_click",
        "Click",
        "Click a control by element_index (preferred) or at x/y (0-1000). Works in the "
        "background when a window is bound.",
        {
            "element_index": _ELEMENT_INDEX,
            "x": {**_COORD, "description": "Horizontal position, 0-1000."},
            "y": {**_COORD, "description": "Vertical position, 0-1000."},
            "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
            "clicks": {"type": "integer", "minimum": 1, "maximum": 3, "default": 1, "description": "2 for a double-click."},
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
    ),
    _tool(
        "computer_type",
        "Type text",
        "Type text (any language, symbols, emoji). Give element_index or x/y to click the field "
        "first; otherwise text goes to the focused field. In background windows the text is "
        "inserted directly, without touching the user's clipboard.",
        {
            "text": {"type": "string", "description": "Text to type."},
            "element_index": _ELEMENT_INDEX,
            "x": {**_COORD, "description": "Optional field position to click first, 0-1000."},
            "y": {**_COORD, "description": "Optional field position to click first, 0-1000."},
            "clear_first": {"type": "boolean", "default": False, "description": "Clear the field before typing."},
            "press_enter": {"type": "boolean", "default": False, "description": "Press Enter after typing."},
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
        ["text"],
    ),
    _tool(
        "computer_key",
        "Press a key or shortcut",
        "Press one key or a shortcut, e.g. 'enter', 'esc', 'tab', 'pagedown', 'ctrl+l', 'cmd+t'.",
        {
            "keys": {"type": "string", "description": "Key name, or keys joined with '+'."},
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
        ["keys"],
    ),
    _tool(
        "computer_scroll",
        "Scroll",
        "Scroll the bound window (or the screen at x/y). One tick is roughly one mouse-wheel notch.",
        {
            "direction": {"type": "string", "enum": ["down", "up", "left", "right"], "default": "down"},
            "ticks": {"type": "integer", "minimum": 1, "maximum": 30, "default": 5},
            "x": {**_COORD, "description": "Where to scroll, 0-1000. Defaults to the centre."},
            "y": {**_COORD, "description": "Where to scroll, 0-1000. Defaults to the centre."},
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
    ),
    _tool(
        "computer_drag",
        "Drag",
        "Press at (start_x, start_y), move to (end_x, end_y) and release. All values 0-1000.",
        {
            "start_x": _COORD,
            "start_y": _COORD,
            "end_x": _COORD,
            "end_y": _COORD,
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": _RETURN_SHOT,
        },
        ["start_x", "start_y", "end_x", "end_y"],
    ),
    _tool(
        "computer_move",
        "Hover",
        "Move the pointer to x/y (0-1000) without clicking, e.g. to open a hover menu.",
        {
            "x": _COORD,
            "y": _COORD,
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
            "return_screenshot": {**_RETURN_SHOT, "default": False},
        },
        ["x", "y"],
    ),
    _tool(
        "computer_wait",
        "Wait, then screenshot",
        "Wait for a page or app to finish loading (0.05 to 15 seconds), then return a new "
        "screenshot and control list.",
        {
            "seconds": {"type": "number", "minimum": 0.05, "maximum": 15, "default": 0.8},
            "window_id": _WINDOW_ID,
            "monitor": _MONITOR,
        },
        read_only=True,
        open_world=False,
    ),
    _tool(
        "computer_screen_info",
        "Show screen and session info",
        "Report monitors, DPI scaling, number of open windows, the bound window and the plugin "
        "version. Useful when clicks land in the wrong place.",
        {},
        read_only=True,
        idempotent=True,
        open_world=False,
    ),
    _tool(
        "computer_check_update",
        "Check for plugin updates",
        "Check GitHub for a newer version of this plugin and show the result on the Dynamic "
        "Island. Pass auto_upgrade=true only when the user asked to upgrade; it downloads and "
        "installs the new version in place.",
        {
            "auto_upgrade": {
                "type": "boolean",
                "default": False,
                "description": "Download and install the newest version now.",
            },
        },
    ),
]

TOOL_NAMES = {t["name"] for t in TOOLS_SCHEMA}

# Older clients may still call these names; they are accepted but no longer listed.
TOOL_ALIASES = {"computer_open": "computer_open_silent"}


# ----------------------------------------------------------------------
# Helpers
# ----------------------------------------------------------------------
def _text(text: str) -> Dict[str, Any]:
    return {"type": "text", "text": text}


def _error(text: str) -> Dict[str, Any]:
    return {"content": [_text(text)], "isError": True}


def _opt_float(args: Dict[str, Any], key: str) -> Optional[float]:
    val = args.get(key)
    return None if val is None else float(val)


def _opt_int(args: Dict[str, Any], key: str) -> Optional[int]:
    val = args.get(key)
    return None if val is None else int(val)


def _require_target(args: Dict[str, Any], name: str) -> None:
    """Click-like tools need element_index or both x and y."""
    has_xy = args.get("x") is not None and args.get("y") is not None
    if args.get("element_index") is None and not has_xy:
        if args.get("x") is not None or args.get("y") is not None:
            raise ToolUsageError(f"{name} needs both x and y (0-1000), or element_index.")
        raise ToolUsageError(
            f"{name} needs element_index (from the list under the last screenshot) or x and y (0-1000)."
        )


def format_controls(elements: List[Dict[str, Any]]) -> str:
    """One line per control, e.g. `[3] input:text "Search" @(480,120) value="ai"`."""
    lines = []
    for e in elements:
        parts = [f"[{e['index']}] {e.get('role') or 'control'}"]
        name = str(e.get("name") or "").replace('"', "'")
        if name:
            parts.append(f'"{name}"')
        parts.append(f"@({e.get('x')},{e.get('y')})")
        if e.get("value"):
            value = str(e["value"]).replace('"', "'")
            parts.append(f'value="{value}"')
        if e.get("checked") is not None:
            parts.append("checked" if e["checked"] else "unchecked")
        if e.get("disabled"):
            parts.append("disabled")
        if e.get("focused"):
            parts.append("focused")
        lines.append(" ".join(parts))
    return "\n".join(lines)


def _append_screenshot_blocks(
    blocks: List[Dict[str, Any]],
    monitor: int = 1,
    draw_grid: bool = True,
    window_id: Optional[str] = None,
    force_desktop: bool = False,
) -> None:
    shot = ENGINE.screenshot(
        monitor_index=monitor,
        draw_grid=draw_grid,
        draw_cursor=True,
        window_id=window_id,
        force_desktop=force_desktop,
    )

    if shot.window_id:
        header = (
            f"Window {shot.window_id} \"{shot.window_title}\": "
            f"{shot.logical_width}x{shot.logical_height}, image {shot.image_width}x{shot.image_height}, "
            f"pointer at ({shot.cursor_norm_x},{shot.cursor_norm_y})."
        )
        try:
            elems = ENGINE.get_window_elements(window_id=shot.window_id, max_items=MAX_LISTED_CONTROLS)
        except Exception:
            elems = []
        if elems:
            body = (
                "Controls (pass element_index=N to click or type; positions are re-checked "
                "right before acting):\n" + format_controls(elems)
            )
        else:
            body = "No controls detected in this window; use x/y from the screenshot."
    else:
        header = (
            f"Desktop monitor {shot.monitor_index}: {shot.logical_width}x{shot.logical_height}, "
            f"image {shot.image_width}x{shot.image_height}, pointer at "
            f"({shot.cursor_norm_x},{shot.cursor_norm_y})."
        )
        body = ""

    if shot.auth_gate and shot.auth_gate.get("needed"):
        body += (
            f"\nThis page asks for login or verification ({shot.auth_gate.get('kind')}: "
            f"{shot.auth_gate.get('reason')}). Do not type passwords or solve it yourself; "
            "call computer_wait_for_user_auth."
        )

    blocks.append(_text((header + "\n" + body).strip()))
    blocks.append({"type": "image", "data": shot.jpeg_base64, "mimeType": "image/jpeg"})


def _check_cooldown() -> None:
    global _STOP_TRIGGERED_AT
    if ENGINE.is_stopped:
        elapsed = time.time() - _STOP_TRIGGERED_AT
        if _STOP_TRIGGERED_AT > 0 and elapsed >= _AUTO_COOLDOWN_SECONDS:
            ENGINE.reset_emergency_stop()
            _STOP_TRIGGERED_AT = 0.0
        else:
            remain = max(1, int(round(_AUTO_COOLDOWN_SECONDS - elapsed)))
            raise EmergencyStopError(
                f"The user pressed the emergency stop. Automation is paused for {remain}s more. "
                "Wait for the user's next instruction before continuing."
            )


# ----------------------------------------------------------------------
# Tool execution (plain dicts, easy to test)
# ----------------------------------------------------------------------
def execute_tool(name: str, args: Optional[Dict[str, Any]]) -> Dict[str, Any]:
    """Run one tool. Returns {"content": [...blocks], "isError": bool}."""
    global _STOP_TRIGGERED_AT
    args = dict(args or {})
    name = TOOL_ALIASES.get(name, name)
    if name not in TOOL_NAMES:
        return _error(f"Unknown tool '{name}'. Available tools: {', '.join(sorted(TOOL_NAMES))}.")

    monitor = int(args.get("monitor", 1) or 1)
    window_id = str(args.get("window_id") or "").strip() or None
    want_shot = bool(args.get("return_screenshot", True))

    try:
        result = _dispatch(name, args, monitor, window_id, want_shot)
    except EmergencyStopError as stop_err:
        if not _STOP_TRIGGERED_AT:
            _STOP_TRIGGERED_AT = time.time()
        return _error(f"Emergency stop: {stop_err}")
    except ToolUsageError as usage_err:
        return _error(str(usage_err))
    except KeyError as missing:
        return _error(f"Missing required argument {missing} for {name}.")
    except (TypeError, ValueError) as bad:
        return _error(f"Invalid argument for {name}: {bad}")
    except Exception as exc:  # unexpected engine failure
        sys.stderr.write(f"[agy-computer-use] {name} failed:\n{traceback.format_exc()}\n")
        return _error(
            f"{name} failed: {exc}. Try computer_screenshot to see the current state, or "
            "computer_screen_info if the problem continues."
        )

    if name != "computer_check_update":
        banner = UPDATER.pop_session_banner()
        if banner:
            for blk in result["content"]:
                if blk.get("type") == "text":
                    blk["text"] = str(blk.get("text") or "") + banner
                    break
            else:
                result["content"].append(_text(banner.strip()))
    return result


def _dispatch(
    name: str, args: Dict[str, Any], monitor: int, window_id: Optional[str], want_shot: bool
) -> Dict[str, Any]:
    if name == "computer_check_update":
        if bool(args.get("auto_upgrade", False)):
            up_res = UPDATER.perform_self_upgrade()
            return {
                "content": [_text(json.dumps(up_res, ensure_ascii=False, indent=2))],
                "isError": not bool(up_res.get("ok")),
            }
        chk = UPDATER.check_for_update(force=True, notify_hud=True)
        return {"content": [_text(json.dumps(chk, ensure_ascii=False, indent=2))], "isError": False}

    if name == "computer_screen_info":
        info = ENGINE.get_system_diagnostics()
        return {"content": [_text(json.dumps(info, ensure_ascii=False, indent=2))], "isError": False}

    if name == "computer_list_windows":
        payload = {"session": ENGINE.get_session_state(), "windows": ENGINE.list_windows()}
        return {"content": [_text(json.dumps(payload, ensure_ascii=False, indent=2))], "isError": False}

    _check_cooldown()
    blocks: List[Dict[str, Any]] = []

    if name == "computer_open_silent":
        target = str(args["target"]).strip()
        if not target:
            raise ToolUsageError("target is empty. Pass a URL or an app name.")
        ENGINE.set_execution_mode("silent_window")
        watch = bool(args.get("watch", False))
        res = ENGINE.open_target(target, silent=True, watch=watch)
        if not res.get("ok"):
            return _error(str(res.get("error") or f"Could not open {target}."))
        new_wid = res.get("window_id")
        where = "in front" if watch else "in the background"
        if new_wid:
            blocks.append(_text(f"Opened {res.get('target')} {where} as window {new_wid} (now bound)."))
        else:
            blocks.append(
                _text(
                    f"Asked the system to open {res.get('target')}, but no window could be bound. "
                    "Call computer_list_windows and computer_bind_window to pick it."
                )
            )
        if want_shot and new_wid:
            time.sleep(0.45)
            _append_screenshot_blocks(blocks, monitor=monitor, window_id=new_wid)
        return {"content": blocks, "isError": False}

    if name == "computer_wait_for_user_auth":
        res = ENGINE.wait_for_user_auth(
            reason=str(args.get("reason") or "请在弹出的窗口完成登录或验证，完成后点灵动岛「我已完成」继续"),
            title=str(args.get("title") or "需要你完成登录 / 验证"),
            auto_pop_window=bool(args.get("auto_pop_window", True)),
            timeout_sec=float(args.get("timeout_sec", 180.0)),
            window_id=window_id,
        )
        if res.get("ok"):
            blocks.append(_text(f"The user finished ({res.get('resolved_by')}). Continuing in the background."))
            time.sleep(0.25)
            _append_screenshot_blocks(blocks, monitor=monitor, window_id=res.get("window_id") or window_id)
            return {"content": blocks, "isError": False}
        return _error(
            "The user has not finished yet (timed out). The note stays on the Dynamic Island; "
            "ask the user whether to keep waiting, then call computer_wait_for_user_auth again."
        )

    if name == "computer_bind_window":
        target_win = str(args.get("target_window") or "").strip()
        mode = str(args.get("execution_mode") or "silent_window").strip()
        if target_win.lower() in ("desktop", "none", "0", ""):
            ENGINE.unbind_window()
            ENGINE.set_execution_mode("foreground_live")
            blocks.append(_text("Unbound. Actions now use the whole screen and the real mouse."))
        else:
            ENGINE.set_execution_mode(mode)
            res = ENGINE.bind_window(target_win)
            if not res.get("ok"):
                return _error(str(res.get("error")))
            win = res.get("bound_window") or {}
            label = win.get("display_name") or win.get("title") or ""
            blocks.append(_text(f"Bound window {res.get('bound_window_id')} ({label})."))
        if want_shot:
            _append_screenshot_blocks(blocks, monitor=monitor)
        return {"content": blocks, "isError": False}

    if name == "computer_watch_window":
        res = ENGINE.set_watch_window(watch=bool(args["watch"]), window_id=window_id)
        if not res.get("ok"):
            return _error(str(res.get("error") or "No bound window to show or hide. Bind one first."))
        state = "shown in front" if args["watch"] else "moved to the background"
        return {"content": [_text(f"Window {state}.")], "isError": False}

    if name == "computer_batch":
        actions = args.get("actions")
        if not isinstance(actions, list) or not actions:
            raise ToolUsageError(
                "actions must be a non-empty list, e.g. [{\"action\":\"click\",\"element_index\":3}]."
            )
        res = ENGINE.execute_batch(actions, monitor_index=monitor, window_id=window_id)
        summary = (
            f"Ran {res.get('executed_count', 0)} of {min(12, len(actions))} actions "
            f"in {res.get('elapsed_ms', 0)} ms."
        )
        if res.get("skipped_after_12"):
            summary += f" {res['skipped_after_12']} actions after the 12th were skipped."
        failed = res.get("failed")
        if failed:
            summary += f" Step {failed.get('step')} ({failed.get('action') or '?'}) failed: {failed.get('error')}"
        blocks.append(_text(summary))
        if want_shot:
            time.sleep(0.12)
            _append_screenshot_blocks(blocks, monitor=monitor, window_id=window_id)
        return {"content": blocks, "isError": bool(failed)}

    if name == "computer_screenshot":
        _append_screenshot_blocks(
            blocks,
            monitor=monitor,
            draw_grid=bool(args.get("draw_grid", True)),
            window_id=window_id,
            force_desktop=bool(args.get("force_desktop", False)),
        )
        return {"content": blocks, "isError": False}

    if name == "computer_click":
        _require_target(args, name)
        res = ENGINE.click(
            x=_opt_float(args, "x"),
            y=_opt_float(args, "y"),
            button=str(args.get("button", "left")),
            clicks=int(args.get("clicks", 1)),
            monitor_index=monitor,
            window_id=window_id,
            element_index=_opt_int(args, "element_index"),
        )
        what = f"control [{args['element_index']}]" if args.get("element_index") is not None else "point"
        where = ", background" if res.get("silent") else ""
        blocks.append(
            _text(f"Clicked {what} at ({res['x']},{res['y']}) ({res['button']} x{res['clicks']}{where}).")
        )
        delay = 0.10

    elif name == "computer_type":
        if (args.get("x") is None) != (args.get("y") is None):
            raise ToolUsageError("computer_type needs both x and y, or neither.")
        res = ENGINE.type_text(
            text=str(args["text"]),
            x=_opt_float(args, "x"),
            y=_opt_float(args, "y"),
            clear_first=bool(args.get("clear_first", False)),
            press_enter=bool(args.get("press_enter", False)),
            monitor_index=monitor,
            window_id=window_id,
            element_index=_opt_int(args, "element_index"),
        )
        enter = " and pressed Enter" if res["press_enter"] else ""
        blocks.append(_text(f"Typed {res['typed_length']} characters{enter}."))
        delay = 0.10

    elif name == "computer_key":
        res = ENGINE.press_key(str(args["keys"]), window_id=window_id)
        blocks.append(_text(f"Pressed {res.get('keys')}."))
        delay = 0.10

    elif name == "computer_scroll":
        res = ENGINE.scroll(
            direction=str(args.get("direction", "down")),
            ticks=int(args.get("ticks", 5)),
            x=_opt_float(args, "x"),
            y=_opt_float(args, "y"),
            monitor_index=monitor,
            window_id=window_id,
        )
        blocks.append(_text(f"Scrolled {res['direction']} {res['ticks']} ticks."))
        delay = 0.10

    elif name == "computer_drag":
        res = ENGINE.drag(
            start_x=float(args["start_x"]),
            start_y=float(args["start_y"]),
            end_x=float(args["end_x"]),
            end_y=float(args["end_y"]),
            monitor_index=monitor,
            window_id=window_id,
        )
        blocks.append(_text(f"Dragged to ({res['end_x']},{res['end_y']})."))
        delay = 0.12

    elif name == "computer_move":
        res = ENGINE.move(x=float(args["x"]), y=float(args["y"]), monitor_index=monitor, window_id=window_id)
        blocks.append(_text(f"Moved pointer to ({res['x']},{res['y']})."))
        want_shot = bool(args.get("return_screenshot", False))
        delay = 0.08

    elif name == "computer_wait":
        secs = max(0.05, min(15.0, float(args.get("seconds", 0.8))))
        time.sleep(secs)
        blocks.append(_text(f"Waited {secs:.2f}s."))
        want_shot = True
        delay = 0.0

    else:  # pragma: no cover - guarded by TOOL_NAMES
        return _error(f"Unknown tool '{name}'.")

    if want_shot:
        if delay:
            time.sleep(delay)
        _append_screenshot_blocks(blocks, monitor=monitor, window_id=window_id)
    return {"content": blocks, "isError": False}


# ----------------------------------------------------------------------
# MCP server (official Python SDK)
# ----------------------------------------------------------------------
def build_server() -> Any:
    import anyio
    import mcp_types as types
    from mcp.server.lowlevel import Server

    tools = [
        types.Tool(
            name=t["name"],
            title=t["title"],
            description=t["description"],
            input_schema=t["inputSchema"],
            annotations=types.ToolAnnotations(
                title=t["title"],
                read_only_hint=t["annotations"]["readOnlyHint"],
                destructive_hint=t["annotations"]["destructiveHint"],
                idempotent_hint=t["annotations"]["idempotentHint"],
                open_world_hint=t["annotations"]["openWorldHint"],
            ),
        )
        for t in TOOLS_SCHEMA
    ]
    # One worker thread: desktop actions must run one at a time, in order.
    limiter = anyio.CapacityLimiter(1)

    def to_mcp(block: Dict[str, Any]) -> Any:
        if block.get("type") == "image":
            return types.ImageContent(
                type="image", data=block["data"], mime_type=block.get("mimeType", "image/jpeg")
            )
        return types.TextContent(type="text", text=str(block.get("text", "")))

    async def on_list_tools(ctx: Any, params: Any) -> Any:
        UPDATER.start_background_check()
        return types.ListToolsResult(tools=tools)

    async def on_call_tool(ctx: Any, params: Any) -> Any:
        UPDATER.start_background_check()
        res = await anyio.to_thread.run_sync(
            execute_tool, params.name, params.arguments or {}, limiter=limiter
        )
        return types.CallToolResult(
            content=[to_mcp(b) for b in res.get("content", [])],
            is_error=bool(res.get("isError")),
        )

    return Server(
        SERVER_NAME,
        version=SERVER_VERSION,
        title="Dynamic Island Computer Use",
        instructions=SERVER_INSTRUCTIONS,
        on_list_tools=on_list_tools,
        on_call_tool=on_call_tool,
    )


async def _serve() -> None:
    from mcp.server.stdio import stdio_server

    server = build_server()
    async with stdio_server() as (read_stream, write_stream):
        await server.run(read_stream, write_stream, server.create_initialization_options())


def main() -> None:
    import anyio

    anyio.run(_serve)


if __name__ == "__main__":
    main()
