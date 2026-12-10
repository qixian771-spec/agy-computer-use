#!/usr/bin/env python3
"""End-to-end verification suite for agy-computer-use v4.

Run with: python tests/verify_all.py   (on Linux, run under Xvfb: xvfb-run -a ...)

Covers:
1. Silent window engine on a real X11 window: background clicks and typing while the
   physical mouse never moves, occluded window capture, watch on/off.
2. Full-desktop foreground mode, DPI coordinate calibration and the corner failsafe.
3. MCP stdio server on the official Python SDK: handshake and handshake-free (2026-07-28)
   calls, the 16 listed tools, the hidden `computer_open` alias.
4. Tool behaviour: clear errors with a next step, control list formatting, batch stops
   at the first failing step.
5. Page-structure targeting: element_index is re-located on the page right before acting.
6. CDP silent browser engine against a mock DevTools endpoint.
7. Safe mcp_config.json merge, plugin bundle (plugin.json, launcher), HUD bridge, updater.
"""

from __future__ import annotations

import base64
import json
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, List, Optional

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from core import __version__  # noqa: E402
from core.desktop_engine import ENGINE, EmergencyStopError, ToolUsageError  # noqa: E402
from core.hud_bridge import HUD, NativeHUDBridge  # noqa: E402
from setup_agy import install_agy_mcp_config, check_agy_mcp_installed  # noqa: E402


def test_silent_window_zero_mouse_steal() -> None:
    """Prove silent background window control does NOT move physical mouse cursor."""
    if not sys.platform.startswith("linux"):
        print("[SKIP] X11 mock window harness runs on Linux/Xvfb")
        return

    import pyautogui
    from Xlib import X, XK, display

    received_clicks: List[tuple] = []
    received_keys: List[str] = []
    ready_evt = threading.Event()
    stop_win_evt = threading.Event()

    def _mock_x11_app() -> None:
        d = display.Display()
        scr = d.screen()
        win = scr.root.create_window(
            160,
            110,
            420,
            300,
            0,
            scr.root_depth,
            X.InputOutput,
            X.CopyFromParent,
            background_pixel=0x162232,
            event_mask=X.ExposureMask | X.ButtonPressMask | X.ButtonReleaseMask | X.KeyPressMask,
        )
        win.set_wm_name("QIXIAN Silent Target Window")
        win.map()
        d.sync()
        ready_evt.set()

        while not stop_win_evt.is_set():
            while d.pending_events() > 0:
                ev = d.next_event()
                if ev.type == X.ButtonPress:
                    received_clicks.append((int(ev.event_x), int(ev.event_y), int(ev.detail)))
                elif ev.type == X.KeyPress:
                    ks = d.keycode_to_keysym(ev.detail, 0)
                    name = XK.keysym_to_string(ks) or chr(ks) if 32 <= ks < 127 else str(ks)
                    received_keys.append(name)
            time.sleep(0.01)
        win.destroy()
        d.close()

    app_thread = threading.Thread(target=_mock_x11_app, daemon=True)
    app_thread.start()
    assert ready_evt.wait(timeout=3.0), "Mock X11 window failed to start"
    time.sleep(0.1)

    try:
        # Park physical mouse at (88, 99) — MUST remain untouched!
        pyautogui.moveTo(88, 99, duration=0.0)
        phys_before = pyautogui.position()
        assert (phys_before.x, phys_before.y) == (88, 99)

        ENGINE.set_execution_mode("silent_window")
        wins = ENGINE.list_windows()
        assert any("QIXIAN Silent Target Window" in w["title"] for w in wins), f"Windows={wins}"

        bind_res = ENGINE.bind_window("QIXIAN Silent Target Window")
        assert bind_res["ok"] is True
        wid = bind_res["bound_window_id"]
        assert wid is not None

        # Execute multi-step batch silently in background!
        t0 = time.time()
        batch_res = ENGINE.execute_batch(
            [
                {"action": "click", "x": 500, "y": 500},
                {"action": "type", "text": "agy2", "press_enter": True},
            ],
            inter_action_delay=0.02,
        )
        elapsed_ms = (time.time() - t0) * 1000.0
        assert batch_res["ok"] is True
        assert batch_res["executed_count"] == 2
        time.sleep(0.08)

        # 1. Physical cursor MUST NOT HAVE MOVED AT ALL!
        phys_after = pyautogui.position()
        assert (phys_after.x, phys_after.y) == (88, 99), (
            f"Physical mouse was stolen! Before={phys_before}, After={phys_after}"
        )

        # 2. Background window MUST have received both the click and keystrokes!
        assert len(received_clicks) >= 1, "Background window did not receive silent click!"
        cx, cy, btn = received_clicks[0]
        assert abs(cx - 210) <= 3 and abs(cy - 150) <= 3 and btn == 1, f"Bad click coords: {received_clicks}"
        assert len(received_keys) >= 5, f"Background window did not receive silent keys: {received_keys}"

        # 3. Single-window screenshot captures only the 420x300 window + AI virtual cursor
        shot = ENGINE.screenshot(draw_grid=True, draw_cursor=True)
        assert shot.execution_mode == "silent_window"
        assert shot.window_id == wid
        assert (shot.image_width, shot.image_height) == (420, 300)
        assert (shot.cursor_norm_x, shot.cursor_norm_y) == (500, 500)

        # 4. Watch toggle (bring forward / tuck behind)
        w_on = ENGINE.set_watch_window(watch=True)
        w_off = ENGINE.set_watch_window(watch=False)
        assert w_on["ok"] is True and w_off["ok"] is True

        ENGINE.unbind_window()
        print(
            f"[PASS] Silent window: 0px physical mouse movement, "
            f"batch click+type in {elapsed_ms:.0f}ms, window shot=420x300"
        )
    finally:
        stop_win_evt.set()
        app_thread.join(timeout=2.0)


def test_foreground_engine_and_overlay(artifact_out: Optional[Path] = None) -> None:
    ENGINE.set_execution_mode("foreground_live")
    diag = ENGINE.get_system_diagnostics()
    assert not diag["gui_error"], f"GUI error: {diag['gui_error']}"
    assert len(diag["monitors"]) >= 1

    sx0, sy0 = ENGINE.norm_to_screen(0, 0, monitor_index=1)
    assert sx0 >= 5 and sy0 >= 5, f"Corner guard failed: {(sx0, sy0)}"

    res_click = ENGINE.click(500, 500, button="left", clicks=1)
    assert res_click["ok"] is True and res_click["silent"] is False

    res_type = ENGINE.type_text("Hello AGY v2!", press_enter=True)
    assert res_type["ok"] is True

    shot = ENGINE.screenshot(monitor_index=1, draw_grid=True, draw_cursor=True)
    raw_bytes = base64.b64decode(shot.jpeg_base64)
    assert len(raw_bytes) > 2000, "Screenshot payload unexpectedly tiny"
    if artifact_out is not None:
        artifact_out.write_bytes(raw_bytes)

    ENGINE.set_execution_mode("silent_window")
    print(
        f"[PASS] Foreground live engine screen={shot.logical_width}x{shot.logical_height}, "
        f"jpeg={len(raw_bytes)//1024}KB"
    )


def test_mcp_stdio_server() -> None:
    """Talk to mcp_server.py over stdio: classic handshake, then handshake-free 2026-07-28."""
    import os

    sub_env = dict(os.environ)
    sub_env["AGY_DISABLE_UPDATE_CHECK"] = "1"

    def start() -> subprocess.Popen:
        return subprocess.Popen(
            [sys.executable, str(ROOT / "mcp_server.py")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=sub_env,
        )

    def rpc(proc: subprocess.Popen, msg: Dict[str, Any]) -> Dict[str, Any]:
        assert proc.stdin is not None and proc.stdout is not None
        proc.stdin.write(json.dumps(msg) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        assert line, f"MCP server closed stdout. stderr={proc.stderr.read() if proc.stderr else ''}"
        return json.loads(line)

    proc = start()
    try:
        r_init = rpc(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "verify_all", "version": "1"},
                },
            },
        )
        info = r_init["result"]["serverInfo"]
        assert info["name"] == "agy-computer-use" and info["version"] == __version__
        assert "computer_open_silent" in r_init["result"]["instructions"]

        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        proc.stdin.flush()

        r_tools = rpc(proc, {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        tools = r_tools["result"]["tools"]
        names = {t["name"] for t in tools}
        assert len(tools) == 16, sorted(names)
        assert "computer_open" not in names  # still callable as an alias, no longer listed
        assert all(t.get("annotations") and t.get("title") for t in tools)

        r_wins = rpc(
            proc,
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
             "params": {"name": "computer_list_windows", "arguments": {}}},
        )
        assert r_wins["result"]["isError"] is False

        r_shot = rpc(
            proc,
            {"jsonrpc": "2.0", "id": 4, "method": "tools/call",
             "params": {"name": "computer_screenshot", "arguments": {"monitor": 1}}},
        )
        kinds = [c["type"] for c in r_shot["result"]["content"]]
        assert r_shot["result"]["isError"] is False and kinds == ["text", "image"], kinds
        assert r_shot["result"]["content"][1]["mimeType"] == "image/jpeg"

        r_bad = rpc(
            proc,
            {"jsonrpc": "2.0", "id": 5, "method": "tools/call",
             "params": {"name": "computer_click", "arguments": {}}},
        )
        assert r_bad["result"]["isError"] is True
        assert "element_index" in r_bad["result"]["content"][0]["text"]
    finally:
        proc.terminate()
        proc.wait(timeout=5)

    # Handshake-free request, as sent by 2026-07-28 clients.
    proc = start()
    try:
        meta = {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "verify_all", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {},
        }
        r_list = rpc(proc, {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta}})
        assert "result" in r_list, r_list
        assert len(r_list["result"]["tools"]) == 16
        r_info = rpc(
            proc,
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"name": "computer_screen_info", "arguments": {}, "_meta": meta}},
        )
        assert r_info["result"]["isError"] is False
        assert json.loads(r_info["result"]["content"][0]["text"])["version"] == __version__
    finally:
        proc.terminate()
        proc.wait(timeout=5)
    print("[PASS] MCP stdio server (official SDK): handshake + handshake-free, 16 tools")


def test_tool_definitions() -> None:
    import mcp_server

    names = [t["name"] for t in mcp_server.TOOLS_SCHEMA]
    assert len(names) == len(set(names)) == 16
    for t in mcp_server.TOOLS_SCHEMA:
        assert t["name"].startswith("computer_")
        assert 20 <= len(t["description"]) <= 600, t["name"]
        assert t["inputSchema"]["type"] == "object"
        for req in t["inputSchema"].get("required", []):
            assert req in t["inputSchema"]["properties"], (t["name"], req)
    assert mcp_server.TOOL_ALIASES["computer_open"] == "computer_open_silent"
    for word in ("gpt", "openai", "autonomous"):
        assert word not in mcp_server.SERVER_INSTRUCTIONS.lower()
    assert not (ROOT / "core" / "autonomous_agent.py").exists()
    print("[PASS] Tool definitions: 16 tools, schemas consistent, no standalone model mode")


def test_tool_errors_and_controls() -> None:
    import mcp_server

    def err_text(name: str, args: Dict[str, Any]) -> str:
        res = mcp_server.execute_tool(name, args)
        assert res["isError"] is True, (name, res)
        return res["content"][0]["text"]

    assert "Available tools" in err_text("computer_fly", {})
    assert "element_index" in err_text("computer_click", {})
    assert "both x and y" in err_text("computer_click", {"x": 10})
    assert "computer_list_windows" in err_text("computer_click", {"x": 1, "y": 1, "window_id": "no-such-window"})
    assert "non-empty list" in err_text("computer_batch", {"actions": []})
    assert "Missing required argument" in err_text("computer_type", {})

    ENGINE.unbind_window()
    msg = err_text("computer_click", {"element_index": 1})
    assert "bound window" in msg, msg

    # Batch stops at the first bad step and names it.
    res = ENGINE.execute_batch([{"action": "wait", "seconds": 0.05}, {"action": "fly"}, {"action": "wait"}])
    assert res["ok"] is False and res["executed_count"] == 1
    assert res["failed"]["step"] == 2 and "Unsupported" in res["failed"]["error"]

    text = mcp_server.format_controls(
        [
            {"index": 1, "role": "input:text", "name": "Search", "x": 480, "y": 120, "value": "ai", "focused": True},
            {"index": 2, "role": "button", "name": 'Say "hi"', "x": 600, "y": 120, "disabled": True},
            {"index": 3, "role": "input:checkbox", "name": "", "x": 10, "y": 900, "checked": False},
        ]
    )
    lines = text.splitlines()
    assert lines[0] == '[1] input:text "Search" @(480,120) value="ai" focused'
    assert lines[1] == "[2] button \"Say 'hi'\" @(600,120) disabled"
    assert lines[2] == "[3] input:checkbox @(10,900) unchecked"
    print("[PASS] Tool errors explain the next step; control list formatting; batch stops at failing step")


def test_page_structure_targeting() -> None:
    """element_index on a browser window is re-located on the page right before acting."""
    from core.cdp_browser import CDPSilentSession

    # The snapshot/locate scripts must at least be valid JavaScript.
    js_check = subprocess.run(
        ["node", "-e", "for (const s of process.argv.slice(1)) new Function('return ' + s.trim());",
         CDPSilentSession._SNAPSHOT_JS % 40, CDPSilentSession._LOCATE_JS % 3],
        capture_output=True, text=True, timeout=20,
    )
    assert js_check.returncode == 0, js_check.stderr

    class FakePage:
        viewport_size = (1000, 800)

        def __init__(self) -> None:
            self.positions = {1: (100.0, 100.0), 2: (500.0, 300.0)}
            self.clicks: List[Any] = []
            self.inserted: List[str] = []

        def get_interactive_elements(self, max_items: int = 40) -> List[Dict[str, Any]]:
            return [
                {"index": i, "role": "button", "name": f"b{i}", "x": int(x), "y": int(y), "width": 80, "height": 30}
                for i, (x, y) in self.positions.items()
            ]

        def locate_element(self, ref: int) -> Optional[Any]:
            return self.positions.get(int(ref))

        def click(self, x: float, y: float, button: str = "left", clicks: int = 1) -> Dict[str, Any]:
            self.clicks.append((round(x), round(y)))
            return {"ok": True, "mode": "silent_cdp"}

        def type_text(self, text: str, norm_x: Any = None, norm_y: Any = None, clear_first: bool = False,
                      press_enter: bool = False) -> Dict[str, Any]:
            if norm_x is not None:
                self.clicks.append((round(norm_x), round(norm_y)))
            self.inserted.append(text)
            return {"ok": True}

        def call(self, method: str, params: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
            return {}

        def get_window_screen_metrics(self) -> None:
            return None

        def detect_auth_gate(self) -> Dict[str, Any]:
            return {"needed": False}

    wm = ENGINE.window_manager
    page = FakePage()
    wid = "cdp-verify"
    wm._cdp_sessions[wid] = page
    try:
        assert ENGINE.get_window_elements(window_id=wid)[1]["name"] == "b2"
        page.positions[2] = (520.0, 640.0)  # page scrolled after the screenshot
        ENGINE.click(element_index=2, window_id=wid)
        assert page.clicks[-1] == (520, 640), page.clicks
        ENGINE.type_text("你好", element_index=1, window_id=wid)
        assert page.clicks[-1] == (100, 100) and page.inserted[-1] == "你好"
        del page.positions[2]  # element removed from the page
        try:
            ENGINE.click(element_index=2, window_id=wid)
            raise AssertionError("click on a removed element should fail")
        except ToolUsageError as exc:
            assert "new computer_screenshot" in str(exc)
        assert len(page.clicks) == 2
    finally:
        wm._cdp_sessions.pop(wid, None)
    print("[PASS] Page-structure targeting: live re-location, clear error when the element is gone")


def test_mcp_and_skill_installer() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        cfg_file = Path(tmp) / "mcp_config.json"
        skill_root = Path(tmp) / "skills"
        cfg_file.write_text(
            json.dumps({"mcpServers": {"existing-db": {"command": "node", "args": ["db.js"]}}}),
            encoding="utf-8",
        )
        res = install_agy_mcp_config(custom_path=cfg_file, skill_roots=[skill_root])
        merged = json.loads(cfg_file.read_text(encoding="utf-8"))
        assert "existing-db" in merged["mcpServers"], "Pre-existing MCP server was lost!"
        entry = merged["mcpServers"]["computer-use"]
        assert entry["env"]["PYTHONIOENCODING"] == "utf-8"
        assert "computer_open_silent" in entry["tools"]
        assert "computer_wait" in entry["tools"]
        assert check_agy_mcp_installed(custom_path=cfg_file)["installed"] is True

        skill_md = skill_root / "computer-use" / "SKILL.md"
        assert skill_md.is_file() and len(res["installed_skills"]) == 1
        assert "name: computer-use" in skill_md.read_text(encoding="utf-8")
        print("[PASS] mcp_config.json merge + global SKILL.md installer")


def test_cdp_silent_websocket_engine() -> None:
    """Verify zero-dependency RFC 6455 WebSocket + CDPSilentSession against a mock CDP browser."""
    import hashlib
    import io
    import socket
    import struct
    from PIL import Image
    from core.cdp_browser import CDPSilentSession

    buf = io.BytesIO()
    Image.new("RGB", (640, 400), (18, 36, 58)).save(buf, format="JPEG")
    sample_b64 = base64.b64encode(buf.getvalue()).decode("ascii")

    cdp_events: List[Dict[str, Any]] = []
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    port = srv.getsockname()[1]
    srv.listen(5)
    stop_srv = threading.Event()

    def _ws_send_frame(conn: socket.socket, text: str) -> None:
        data = text.encode("utf-8")
        hdr = bytearray([0x81])
        if len(data) < 126:
            hdr.append(len(data))
        elif len(data) < 65536:
            hdr.append(126)
            hdr.extend(struct.pack("!H", len(data)))
        else:
            hdr.append(127)
            hdr.extend(struct.pack("!Q", len(data)))
        conn.sendall(bytes(hdr) + data)

    def _ws_recv_frame(conn: socket.socket) -> Optional[str]:
        head = conn.recv(2)
        if len(head) < 2:
            return None
        masked = bool(head[1] & 0x80)
        length = head[1] & 0x7F
        if length == 126:
            length = struct.unpack("!H", conn.recv(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", conn.recv(8))[0]
        mask_key = conn.recv(4) if masked else b""
        payload = bytearray()
        while len(payload) < length:
            chunk = conn.recv(length - len(payload))
            if not chunk:
                break
            payload.extend(chunk)
        if masked:
            payload = bytearray(b ^ mask_key[i % 4] for i, b in enumerate(payload))
        return payload.decode("utf-8")

    def _mock_cdp_loop() -> None:
        srv.settimeout(0.3)
        while not stop_srv.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                raw = b""
                while b"\r\n\r\n" not in raw:
                    c = conn.recv(4096)
                    if not c:
                        break
                    raw += c
                req_text = raw.decode("latin1", errors="replace")
                if req_text.startswith("GET /json/list"):
                    body = json.dumps(
                        [
                            {
                                "type": "page",
                                "url": "https://www.bilibili.com",
                                "webSocketDebuggerUrl": f"ws://127.0.0.1:{port}/devtools/page/1",
                            }
                        ]
                    ).encode("utf-8")
                    conn.sendall(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                        + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
                        + body
                    )
                elif "Upgrade: websocket" in req_text:
                    ws_key = ""
                    for line in req_text.split("\r\n"):
                        if line.lower().startswith("sec-websocket-key:"):
                            ws_key = line.split(":", 1)[1].strip()
                    accept = base64.b64encode(
                        hashlib.sha1((ws_key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
                    ).decode("ascii")
                    conn.sendall(
                        (
                            "HTTP/1.1 101 Switching Protocols\r\n"
                            "Upgrade: websocket\r\n"
                            "Connection: Upgrade\r\n"
                            f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                        ).encode("ascii")
                    )
                    while not stop_srv.is_set():
                        msg_txt = _ws_recv_frame(conn)
                        if not msg_txt:
                            break
                        req_obj = json.loads(msg_txt)
                        cdp_events.append(req_obj)
                        m = req_obj["method"]
                        res_payload: Dict[str, Any] = {}
                        if m == "Page.getLayoutMetrics":
                            res_payload = {"cssLayoutViewport": {"clientWidth": 640, "clientHeight": 400}}
                        elif m == "Page.captureScreenshot":
                            res_payload = {"data": sample_b64}
                        _ws_send_frame(conn, json.dumps({"id": req_obj["id"], "result": res_payload}))

    th = threading.Thread(target=_mock_cdp_loop, daemon=True)
    th.start()
    try:
        sess = CDPSilentSession(port)
        assert sess.wait_until_ready(timeout=2.5) is True
        img = sess.capture_screenshot()
        assert img is not None and img.size == (640, 400)
        r_type = sess.type_text("你好B站🚀", norm_x=500, norm_y=250, press_enter=True)
        assert r_type["ok"] is True and r_type["mode"] == "silent_cdp_insert_text"
        methods = [e["method"] for e in cdp_events]
        assert "Input.dispatchMouseEvent" in methods
        assert "Input.insertText" in methods
        assert "Input.dispatchKeyEvent" in methods
        sess.close()
        print("[PASS] CDP Silent Browser Engine (RFC 6455 WebSocket + Page.captureScreenshot + Chinese Input.insertText)")
    finally:
        stop_srv.set()
        srv.close()
        th.join(timeout=1.5)


def test_native_hud_bridge_and_stop() -> None:
    """Verify v3.2 NativeHUDBridge UDP telemetry + PLUGIN_DATA binary lookup + Dynamic Island auth."""
    import os
    import socket

    udp_srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp_srv.bind(("127.0.0.1", 0))
    udp_srv.settimeout(0.5)
    port = udp_srv.getsockname()[1]

    with tempfile.TemporaryDirectory() as tmp:
        # Verify PLUGIN_DATA/bin/agy-hud lookup for read-only Marketplace plugin installs
        fake_hud = Path(tmp) / "bin" / "agy-hud"
        fake_hud.parent.mkdir(parents=True, exist_ok=True)
        fake_hud.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_hud.chmod(0o755)
        old_pd = os.environ.get("PLUGIN_DATA")
        os.environ["PLUGIN_DATA"] = tmp

        bridge = NativeHUDBridge()
        bridge.enabled = True
        assert bridge._find_hud_binary() == fake_hud
        if old_pd is None:
            os.environ.pop("PLUGIN_DATA", None)
        else:
            os.environ["PLUGIN_DATA"] = old_pd

        bridge.port = port
        bridge.state_file = Path(tmp) / "hud_state.json"
        bridge.pid_file = Path(tmp) / "hud.pid"
        bridge.pid_file.write_text(f"{os.getpid()}\n", encoding="utf-8")

        bridge.notify_cursor(
            620,
            340,
            kind="click",
            badge="Click",
            text="正在后台操作: 点击搜索框",
            pid=12345,
            bounds=[100, 80, 1280, 800],
            inset_top=78,
            content_size=[1280, 722],
        )
        raw, _ = udp_srv.recvfrom(8192)
        pkt = json.loads(raw.decode("utf-8"))
        assert pkt["cmd"] == "cursor"
        assert pkt["nx"] == 620.0 and pkt["ny"] == 340.0
        assert pkt["kind"] == "click" and pkt["inset_top"] == 78.0

        req_ts = time.time()
        bridge.notify_auth("需要扫码登录小红书", "扫码后自动切回后台继续执行", pop_window=True, pid=12345)
        raw_auth, _ = udp_srv.recvfrom(8192)
        pkt_auth = json.loads(raw_auth.decode("utf-8"))
        assert pkt_auth["cmd"] == "auth" and pkt_auth["phase"] == "auth"

        bridge.state_file.write_text(
            json.dumps(
                {
                    "watching": False,
                    "auth_active": False,
                    "auth_resolved_ts": req_ts + 0.5,
                    "stop_ts": time.time() + 1.0,
                }
            ),
            encoding="utf-8",
        )
        assert bridge.check_auth_resolved(req_ts) is True
        assert bridge.check_stop_clicked() is True
        assert bridge.check_stop_clicked() is False
        bridge.clear_stop()

    udp_srv.close()
    print("[PASS] Dynamic Island HUD bridge (UDP telemetry, PLUGIN_DATA lookup, stop)")


def test_official_marketplace_plugin_bundle() -> None:
    """Strictly validate plugin.json, assets/logo.svg, mcp_config.json, SKILL.md, and mcp_launcher.mjs."""
    import os
    import re
    import xml.etree.ElementTree as ET

    manifest_path = ROOT / "plugin.json"
    assert manifest_path.is_file(), "Missing plugin.json at plugin root"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

    allowed_keys = {
        "$schema",
        "name",
        "displayName",
        "description",
        "version",
        "disabled",
        "logo",
        "suggestedPrompts",
        "skills",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
        "extensions",
    }
    unknown_keys = set(manifest.keys()) - allowed_keys
    assert not unknown_keys, f"Forbidden extra keys in plugin.json: {unknown_keys}"
    assert manifest["$schema"] == "https://antigravity.google/schemas/v1/plugin.json"
    assert re.match(r"^[a-z0-9]+(-[a-z0-9]+)*$", manifest["name"])
    for forbidden_prefix in ("antigravity", "gemini", "claude", "cursor"):
        assert not manifest["name"].startswith(forbidden_prefix)
        assert not manifest["displayName"].lower().startswith(forbidden_prefix)
    for forbidden_suffix in ("plugin", "mcp"):
        assert not manifest["displayName"].lower().endswith(forbidden_suffix)
    assert re.match(r"^\d+\.\d+\.\d+$", manifest["version"])
    assert 1 <= len(manifest["suggestedPrompts"]) <= 3
    assert manifest["author"]["name"] == "QIXIAN"
    assert (ROOT / "LICENSE").is_file(), "Missing LICENSE"
    assert (ROOT / "README.md").is_file(), "Missing README.md"
    assert not (ROOT / "AGENTS.md").exists(), "Root AGENTS.md triggers agy plugin validate --strict warning!"

    # Validate 1:1 square SVG >= 128x128
    logo_path = ROOT / manifest["logo"]
    assert logo_path.is_file(), f"Missing logo file: {logo_path}"
    svg_root = ET.fromstring(logo_path.read_text(encoding="utf-8"))
    vb = [float(v) for v in svg_root.attrib["viewBox"].split()]
    assert len(vb) == 4 and vb[2] == vb[3] and vb[2] >= 128

    # Validate skills/<name>/SKILL.md directory match
    skill_md = ROOT / "skills" / "computer-use" / "SKILL.md"
    assert skill_md.is_file()
    skill_txt = skill_md.read_text(encoding="utf-8")
    assert skill_txt.startswith("---\nname: computer-use\n")

    # Validate mcp_config.json & executable scripts/mcp_launcher.mjs
    mcp_cfg = json.loads((ROOT / "mcp_config.json").read_text(encoding="utf-8"))
    desktop_srv = mcp_cfg["mcpServers"]["desktop"]
    assert desktop_srv["command"] == "node"
    assert desktop_srv["args"] == ["${PLUGIN_ROOT}/scripts/mcp_launcher.mjs"]
    assert "env" not in desktop_srv or (
        "PLUGIN_ROOT" not in desktop_srv["env"] and "PLUGIN_DATA" not in desktop_srv["env"]
    )
    launcher = ROOT / "scripts" / "mcp_launcher.mjs"
    assert launcher.is_file() and os.access(launcher, os.X_OK), "scripts/mcp_launcher.mjs must be chmod 0755!"

    # End-to-end test of `node scripts/mcp_launcher.mjs` simulating Antigravity Plugin runtime
    with tempfile.TemporaryDirectory() as tmp_data:
        env = dict(os.environ)
        env["PLUGIN_ROOT"] = str(ROOT)
        env["PLUGIN_DATA"] = tmp_data
        env["AGY_DISABLE_UPDATE_CHECK"] = "1"
        proc = subprocess.Popen(
            ["node", str(launcher)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        try:
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "clientInfo": {"name": "verify_all", "version": "1"},
                        },
                    }
                )
                + "\n"
            )
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}) + "\n")
            proc.stdin.flush()
            r1 = json.loads(proc.stdout.readline())
            r2 = json.loads(proc.stdout.readline())
            assert r1["result"]["serverInfo"]["version"] == __version__ == manifest["version"]
            assert len(r2["result"]["tools"]) == 16
        finally:
            proc.terminate()
            proc.wait(timeout=5)

    print("[PASS] Antigravity plugin bundle (plugin.json, logo, mcp_config.json, launcher)")


def test_auto_update_checker_and_hud() -> None:
    """Verify flexible SemVer ('1.1.1' vs '2.1'), Dynamic Island UDP 'update' prompt, 12h snooze, and 1-click OTA upgrade."""
    import io
    import os
    import socket
    import tarfile
    from http.server import BaseHTTPRequestHandler
    from core.updater import AutoUpdater, get_local_version, is_newer_version

    # 1. Flexible SemVer edge cases (including user's exact example: 1.1.1 vs 2.1!)
    assert is_newer_version("1.1.1", "2.1") is True
    assert is_newer_version("1。1.1", "v2.1") is True
    assert is_newer_version("2.1", "2.1.0") is False
    assert is_newer_version("2.1.0", "2.1") is False
    assert is_newer_version("3.2.2", "3.3.0") is True
    assert is_newer_version("3.3.0", "3.2.9") is False
    assert is_newer_version("3.3.0-beta.1", "3.3.0") is True
    assert is_newer_version("3.3.0", "3.3.0-rc1") is False

    # 2. Build an in-memory mock GitHub tarball for version 2.1
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w:gz") as tf:
        manifest_bytes = json.dumps({"name": "qixian-computer-use", "version": "2.1"}, indent=2).encode("utf-8")
        ti = tarfile.TarInfo(name="agy-computer-use-main/plugin.json")
        ti.size = len(manifest_bytes)
        tf.addfile(ti, io.BytesIO(manifest_bytes))

        readme_bytes = b"# Upgraded to v2.1\n"
        ti2 = tarfile.TarInfo(name="agy-computer-use-main/README.md")
        ti2.size = len(readme_bytes)
        tf.addfile(ti2, io.BytesIO(readme_bytes))
    mock_tar_bytes = tar_buf.getvalue()

    class _MockGitHubHandler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            if self.path == "/releases/latest":
                body = json.dumps(
                    {
                        "tag_name": "v2.1",
                        "html_url": "https://github.com/qixian771-spec/agy-computer-use/releases/tag/v2.1",
                        "body": "### 新增自动更新提示与灵动岛一键无感热升级！",
                    }
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)
            elif self.path == "/main/plugin.json":
                body = json.dumps({"version": "2.1"}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)
            elif self.path == "/tarball/main":
                self.send_response(200)
                self.send_header("Content-Type", "application/gzip")
                self.end_headers()
                self.wfile.write(mock_tar_bytes)
            else:
                self.send_response(404)
                self.end_headers()

    srv = ThreadingHTTPServer(("127.0.0.1", 0), _MockGitHubHandler)
    srv_port = srv.server_address[1]
    srv_thread = threading.Thread(target=srv.serve_forever, daemon=True)
    srv_thread.start()

    udp_srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp_srv.bind(("127.0.0.1", 0))
    udp_srv.settimeout(2.0)
    hud_port = udp_srv.getsockname()[1]

    old_env = {
        k: os.environ.get(k)
        for k in ("PLUGIN_DATA", "AGY_UPDATE_API_URL", "AGY_UPDATE_MANIFEST_URL", "AGY_UPDATE_TARBALL_URL")
    }
    orig_hud_enabled = HUD.enabled
    orig_hud_port = HUD.port
    orig_hud_pid_file = HUD.pid_file
    orig_hud_state_file = HUD.state_file
    orig_hud_sock = HUD._sock

    try:
        with tempfile.TemporaryDirectory() as tmp_dir_s:
            tmp_dir = Path(tmp_dir_s)
            os.environ["PLUGIN_DATA"] = str(tmp_dir / "pdata")
            os.environ["AGY_UPDATE_API_URL"] = f"http://127.0.0.1:{srv_port}/releases/latest"
            os.environ["AGY_UPDATE_MANIFEST_URL"] = f"http://127.0.0.1:{srv_port}/main/plugin.json"
            os.environ["AGY_UPDATE_TARBALL_URL"] = f"http://127.0.0.1:{srv_port}/tarball/main"

            HUD.enabled = True
            HUD.port = hud_port
            HUD._sock = None
            HUD.pid_file = tmp_dir / "hud.pid"
            HUD.pid_file.write_text(f"{os.getpid()}\n", encoding="utf-8")
            HUD.state_file = tmp_dir / "hud_state.json"
            HUD.state_file.write_text("{}", encoding="utf-8")

            updater = AutoUpdater()
            chk = updater.check_for_update(force=True, notify_hud=True, current_ver_override="1.1.1")
            assert chk["ok"] is True
            assert chk["has_update"] is True
            assert chk["current_version"] == "1.1.1"
            assert chk["latest_version"] == "2.1"

            # Verify MacBook Dynamic Island received UDP `cmd: "update"` packet!
            raw_pkt, _ = udp_srv.recvfrom(8192)
            pkt = json.loads(raw_pkt.decode("utf-8"))
            assert pkt["cmd"] == "update"
            assert pkt["current_ver"] == "1.1.1" and pkt["latest_ver"] == "2.1"
            assert "v2.1" in pkt["title"] and "v1.1.1" in pkt["title"]

            # Verify 1-time session banner emits once then stays quiet
            b1 = updater.pop_session_banner()
            b2 = updater.pop_session_banner()
            assert "v2.1" in b1 and "v1.1.1" in b1
            assert b2 == ""

            # Verify Dynamic Island "稍后提醒" snooze suppresses non-forced prompt for 2.1
            HUD.state_file.write_text(
                json.dumps({"update_snoozed_ver": "2.1", "update_snoozed_ts": time.time()}),
                encoding="utf-8",
            )
            updater2 = AutoUpdater()
            chk_snoozed = updater2.check_for_update(force=False, notify_hud=True, current_ver_override="1.1.1")
            assert chk_snoozed["has_update"] is True
            assert chk_snoozed["snoozed"] is True
            assert updater2.pop_session_banner() == ""

            # Verify 1-Click Self-Upgrade upgrades fake local install directory from 1.1.1 -> 2.1!
            fake_install = tmp_dir / "local_install"
            fake_install.mkdir(parents=True, exist_ok=True)
            (fake_install / "plugin.json").write_text(json.dumps({"version": "1.1.1"}), encoding="utf-8")
            assert get_local_version(fake_install) == "1.1.1"

            up_res = updater.perform_self_upgrade(target_dir=fake_install)
            assert up_res["ok"] is True
            assert up_res["previous_version"] == "1.1.1"
            assert up_res["upgraded_version"] == "2.1"
            assert get_local_version(fake_install) == "2.1"
    finally:
        for k, v in old_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        if HUD._sock is not None and HUD._sock is not orig_hud_sock:
            HUD._sock.close()
        HUD.enabled = orig_hud_enabled
        HUD.port = orig_hud_port
        HUD.pid_file = orig_hud_pid_file
        HUD.state_file = orig_hud_state_file
        HUD._sock = orig_hud_sock
        udp_srv.close()
        srv.shutdown()

    print("[PASS] Update checker, Dynamic Island prompt and in-place upgrade")


if __name__ == "__main__":
    out_img = Path(sys.argv[1]) if len(sys.argv) > 1 else None
    test_tool_definitions()
    test_tool_errors_and_controls()
    test_page_structure_targeting()
    test_mcp_and_skill_installer()
    test_cdp_silent_websocket_engine()
    test_silent_window_zero_mouse_steal()
    test_foreground_engine_and_overlay(out_img)
    test_mcp_stdio_server()
    test_native_hud_bridge_and_stop()
    test_official_marketplace_plugin_bundle()
    test_auto_update_checker_and_hud()
    print(f"\nAll agy-computer-use v{__version__} checks passed.")



