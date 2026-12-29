#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use image::RgbImage;
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ButtonReleaseEvent, ConfigureWindowAux, ConnectionExt, EventMask,
    ImageFormat, InputFocus, KeyButMask, KeyPressEvent, KeyReleaseEvent, MapState,
    MotionNotifyEvent, StackMode, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::rust_connection::RustConnection;

use crate::platform::{
    compute_tile_signature, finalize_rgb_capture, tile_diff_pct, PlatformBackend,
};
use crate::types::{
    now_unix_secs, CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult, MonitorGeometry,
    SemanticActResult, SnapshotResult, WindowInfo,
};

pub struct LinuxBackend;

impl LinuxBackend {
    pub fn new() -> Self {
        Self
    }

    fn connect() -> Result<(RustConnection, usize)> {
        RustConnection::connect(None)
            .map_err(|e| anyhow!("Failed to connect to X11 display: {e}"))
    }

    fn parse_wid(window_id: &str) -> Result<Window> {
        window_id
            .trim()
            .parse::<u32>()
            .map_err(|_| anyhow!("Invalid X11 window id: {window_id}"))
    }

    fn get_win_title(conn: &RustConnection, win: Window) -> String {
        let net_wm = conn.intern_atom(false, b"_NET_WM_NAME").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
        let candidates = [net_wm, Some(u32::from(AtomEnum::WM_NAME))];
        for atom_opt in candidates {
            let Some(atom) = atom_opt else { continue };
            if let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::ANY, 0, 256) {
                if let Ok(reply) = cookie.reply() {
                    if !reply.value.is_empty() {
                        let s = String::from_utf8_lossy(&reply.value)
                            .trim_matches('\0')
                            .trim()
                            .to_string();
                        if !s.is_empty() {
                            return s;
                        }
                    }
                }
            }
        }
        String::new()
    }

    fn get_win_pid(conn: &RustConnection, win: Window) -> u32 {
        let Some(atom) = conn
            .intern_atom(false, b"_NET_WM_PID")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
        else {
            return 0;
        };
        if let Ok(cookie) = conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1) {
            if let Ok(reply) = cookie.reply() {
                if let Some(mut iter) = reply.value32() {
                    return iter.next().unwrap_or(0);
                }
            }
        }
        0
    }

    fn get_win_class(conn: &RustConnection, win: Window) -> String {
        if let Ok(cookie) = conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    let parts: Vec<&str> = reply
                        .value
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| std::str::from_utf8(s).ok())
                        .collect();
                    if let Some(last) = parts.last() {
                        return (*last).to_string();
                    }
                }
            }
        }
        String::new()
    }

    fn abs_geometry(conn: &RustConnection, root: Window, win: Window) -> Option<(i32, i32, i32, i32)> {
        let attrs = conn.get_window_attributes(win).ok()?.reply().ok()?;
        if attrs.map_state != MapState::VIEWABLE {
            return None;
        }
        let geom = conn.get_geometry(win).ok()?.reply().ok()?;
        let trans = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
        Some((
            trans.dst_x as i32,
            trans.dst_y as i32,
            geom.width as i32,
            geom.height as i32,
        ))
    }

    fn capture_drawable_rgb(conn: &RustConnection, win: Window) -> Result<(RgbImage, u32, u32)> {
        let geom = conn
            .get_geometry(win)
            .map_err(|e| anyhow!("{e}"))?
            .reply()
            .map_err(|e| anyhow!("{e}"))?;
        let w = geom.width;
        let h = geom.height;
        if w <= 2 || h <= 2 {
            return Err(anyhow!("X11 drawable too small: {w}x{h}"));
        }
        let img_reply = conn
            .get_image(ImageFormat::Z_PIXMAP, win, 0, 0, w, h, u32::MAX)
            .map_err(|e| anyhow!("{e}"))?
            .reply()
            .map_err(|e| anyhow!("{e}"))?;

        let raw = &img_reply.data;
        let pixels = (w as usize) * (h as usize);
        let mut rgb = Vec::with_capacity(pixels * 3);
        if raw.len() >= pixels * 4 {
            for px in raw.chunks_exact(4).take(pixels) {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }
        } else if raw.len() >= pixels * 3 {
            for px in raw.chunks_exact(3).take(pixels) {
                rgb.push(px[2]);
                rgb.push(px[1]);
                rgb.push(px[0]);
            }
        } else {
            return Err(anyhow!("Unexpected X11 image depth/byte length"));
        }
        let img = RgbImage::from_raw(w as u32, h as u32, rgb)
            .ok_or_else(|| anyhow!("Failed to assemble RgbImage"))?;
        Ok((img, w as u32, h as u32))
    }

    fn send_button_to_window(
        window_id: &str,
        nx: f64,
        ny: f64,
        button_num: u8,
        clicks: u32,
    ) -> Result<Value> {
        let win = Self::parse_wid(window_id)?;
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let geom = conn.get_geometry(win)?.reply()?;
        let width = (geom.width as i32).max(1);
        let height = (geom.height as i32).max(1);
        let cx = ((nx.clamp(0.0, 1000.0) / 1000.0) * (width - 1).max(1) as f64).round() as i16;
        let cy = ((ny.clamp(0.0, 1000.0) / 1000.0) * (height - 1).max(1) as f64).round() as i16;
        let abs = conn.translate_coordinates(win, root, cx, cy)?.reply()?;
        let (rx, ry) = (abs.dst_x, abs.dst_y);

        let motion = MotionNotifyEvent {
            response_type: MOTION_NOTIFY_EVENT,
            detail: 0,
            sequence: 0,
            time: x11rb::CURRENT_TIME,
            root,
            event: win,
            child: x11rb::NONE,
            root_x: rx,
            root_y: ry,
            event_x: cx,
            event_y: cy,
            state: KeyButMask::default(),
            same_screen: true,
        };
        conn.send_event(true, win, EventMask::POINTER_MOTION, motion)?;

        for _ in 0..clicks.clamp(1, 3) {
            let press = ButtonPressEvent {
                response_type: BUTTON_PRESS_EVENT,
                detail: button_num,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                root,
                event: win,
                child: x11rb::NONE,
                root_x: rx,
                root_y: ry,
                event_x: cx,
                event_y: cy,
                state: KeyButMask::default(),
                same_screen: true,
            };
            let release = ButtonReleaseEvent {
                response_type: BUTTON_RELEASE_EVENT,
                detail: button_num,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                root,
                event: win,
                child: x11rb::NONE,
                root_x: rx,
                root_y: ry,
                event_x: cx,
                event_y: cy,
                state: KeyButMask::BUTTON1,
                same_screen: true,
            };
            conn.send_event(true, win, EventMask::BUTTON_PRESS, press)?;
            conn.flush()?;
            thread::sleep(Duration::from_millis(10));
            conn.send_event(true, win, EventMask::BUTTON_RELEASE, release)?;
            conn.flush()?;
        }
        conn.sync()?;
        Ok(json!({
            "ok": true,
            "mode": "silent_x11_xsendevent",
            "client_x": cx,
            "client_y": cy,
            "screen_x": rx,
            "screen_y": ry,
        }))
    }

    fn keysym_for_token(token: &str) -> u32 {
        match token.trim().to_ascii_lowercase().as_str() {
            "enter" | "return" => 0xFF0D,
            "esc" | "escape" => 0xFF1B,
            "backspace" => 0xFF08,
            "tab" => 0xFF09,
            "space" => 0x0020,
            "delete" => 0xFFFF,
            "home" => 0xFF50,
            "left" => 0xFF51,
            "up" => 0xFF52,
            "right" => 0xFF53,
            "down" => 0xFF54,
            "pageup" => 0xFF55,
            "pagedown" => 0xFF56,
            "end" => 0xFF57,
            "f1" => 0xFFBE,
            "f2" => 0xFFBF,
            "f3" => 0xFFC0,
            "f4" => 0xFFC1,
            "f5" => 0xFFC2,
            "f6" => 0xFFC3,
            "f7" => 0xFFC4,
            "f8" => 0xFFC5,
            "f9" => 0xFFC6,
            "f10" => 0xFFC7,
            "f11" => 0xFFC8,
            "f12" => 0xFFC9,
            s if s.chars().count() == 1 => s.chars().next().unwrap() as u32,
            _ => 0,
        }
    }

    fn keysym_to_keycode(conn: &RustConnection, keysym: u32) -> Option<u8> {
        if keysym == 0 {
            return None;
        }
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        for (i, chunk) in reply.keysyms.chunks(per).enumerate() {
            if chunk.contains(&keysym) {
                return Some(min_kc.saturating_add(i as u8));
            }
        }
        None
    }

    fn send_keys_to_window(conn: &RustConnection, root: Window, win: Window, keys: &str) -> Result<Value> {
        let parts: Vec<String> = keys
            .replace('-', "+")
            .split('+')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(anyhow!("Empty key specification"));
        }
        let mut mask = KeyButMask::default();
        for m in &parts[..parts.len() - 1] {
            match m.to_ascii_lowercase().as_str() {
                "shift" => mask |= KeyButMask::SHIFT,
                "ctrl" | "control" => mask |= KeyButMask::CONTROL,
                "alt" | "option" => mask |= KeyButMask::MOD1,
                "win" | "super" | "cmd" | "command" => mask |= KeyButMask::MOD4,
                _ => {}
            }
        }
        let ks = Self::keysym_for_token(parts.last().unwrap());
        if let Some(kc) = Self::keysym_to_keycode(conn, ks) {
            let press = KeyPressEvent {
                response_type: KEY_PRESS_EVENT,
                detail: kc,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                root,
                event: win,
                child: x11rb::NONE,
                root_x: 1,
                root_y: 1,
                event_x: 1,
                event_y: 1,
                state: mask,
                same_screen: true,
            };
            let release = KeyReleaseEvent {
                response_type: KEY_RELEASE_EVENT,
                detail: kc,
                sequence: 0,
                time: x11rb::CURRENT_TIME,
                root,
                event: win,
                child: x11rb::NONE,
                root_x: 1,
                root_y: 1,
                event_x: 1,
                event_y: 1,
                state: mask,
                same_screen: true,
            };
            conn.send_event(true, win, EventMask::KEY_PRESS, press)?;
            conn.send_event(true, win, EventMask::KEY_RELEASE, release)?;
            conn.sync()?;
        }
        Ok(json!({ "ok": true, "mode": "silent_x11_xsendevent", "keys": parts.join("+") }))
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformBackend for LinuxBackend {
    fn name(&self) -> &'static str {
        "linux_x11"
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        let Ok((conn, screen_num)) = Self::connect() else {
            return vec![];
        };
        let root = conn.setup().roots[screen_num].root;
        let mut results = Vec::new();
        let mut seen = HashSet::new();

        fn walk(
            conn: &RustConnection,
            root: Window,
            parent: Window,
            depth: usize,
            seen: &mut HashSet<Window>,
            out: &mut Vec<WindowInfo>,
        ) {
            if depth > 4 {
                return;
            }
            let Ok(cookie) = conn.query_tree(parent) else {
                return;
            };
            let Ok(tree) = cookie.reply() else {
                return;
            };
            for &ch in tree.children.iter().rev() {
                if !seen.insert(ch) {
                    continue;
                }
                let title = LinuxBackend::get_win_title(conn, ch);
                let geom = LinuxBackend::abs_geometry(conn, root, ch);
                if !title.is_empty() {
                    if let Some((left, top, w, h)) = geom {
                        if w >= 60 && h >= 50 {
                            out.push(WindowInfo {
                                window_id: ch.to_string(),
                                pid: LinuxBackend::get_win_pid(conn, ch),
                                app: LinuxBackend::get_win_class(conn, ch),
                                title,
                                left,
                                top,
                                width: w,
                                height: h,
                                is_foreground: out.is_empty(),
                                is_minimized: false,
                            });
                            continue;
                        }
                    }
                }
                walk(conn, root, ch, depth + 1, seen, out);
            }
        }

        walk(&conn, root, root, 0, &mut seen, &mut results);
        results
    }

    fn get_window(&self, window_id: &str) -> Option<WindowInfo> {
        self.list_windows()
            .into_iter()
            .find(|w| w.window_id == window_id)
    }

    fn set_visibility(&self, window_id: &str, watch: bool) -> bool {
        let Ok(win) = Self::parse_wid(window_id) else {
            return false;
        };
        let Ok((conn, _)) = Self::connect() else {
            return false;
        };
        let mode = if watch {
            StackMode::ABOVE
        } else {
            StackMode::BELOW
        };
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(mode));
        if watch {
            let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
        }
        conn.sync().is_ok()
    }

    fn warm_stream(&self, _window_id: Option<&str>, _monitor: u32) -> bool {
        true
    }

    fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult> {
        let started = Instant::now();
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let (drawable, title, source) = if let Some(wid) = opts.window_id.as_deref() {
            let win = Self::parse_wid(wid)?;
            (win, Self::get_win_title(&conn, win), "x11_get_image")
        } else {
            (root, format!("Monitor #{}", opts.monitor), "x11_root_get_image")
        };
        let (img, lw, lh) = Self::capture_drawable_rgb(&conn, drawable)?;
        finalize_rgb_capture(img, opts, lw, lh, title, source, started)
    }

    fn frame_sig(&self, window_id: Option<&str>, _monitor: u32) -> Option<ChangeBaseline> {
        let (conn, screen_num) = Self::connect().ok()?;
        let drawable = if let Some(wid) = window_id {
            Self::parse_wid(wid).ok()?
        } else {
            conn.setup().roots[screen_num].root
        };
        let (img, _, _) = Self::capture_drawable_rgb(&conn, drawable).ok()?;
        let (frame_hash, tiles) = compute_tile_signature(&img);
        Some(ChangeBaseline {
            frame_hash,
            tiles,
            dom_hash: String::new(),
            load_ts: 0.0,
            timestamp: now_unix_secs(),
        })
    }

    fn wait_change(
        &self,
        window_id: Option<&str>,
        monitor: u32,
        baseline: &ChangeBaseline,
        timeout_ms: f64,
        settle_ms: f64,
    ) -> ChangeResult {
        let started = Instant::now();
        let deadline = Duration::from_millis(timeout_ms.max(20.0) as u64);
        let settle = Duration::from_millis(settle_ms.max(10.0) as u64);
        let mut last_hash = baseline.frame_hash.clone();
        let mut last_diff = 0.0;
        let mut changed_at: Option<Instant> = None;

        while started.elapsed() < deadline {
            if let Some(sig) = self.frame_sig(window_id, monitor) {
                let diff = if !baseline.tiles.is_empty() {
                    tile_diff_pct(&baseline.tiles, &sig.tiles)
                } else if sig.frame_hash != baseline.frame_hash {
                    100.0
                } else {
                    0.0
                };
                if diff >= 0.5 || sig.frame_hash != baseline.frame_hash {
                    last_diff = diff.max(1.0);
                    if sig.frame_hash != last_hash {
                        last_hash = sig.frame_hash;
                        changed_at = Some(Instant::now());
                    } else if let Some(t) = changed_at {
                        if t.elapsed() >= settle {
                            return ChangeResult {
                                changed: true,
                                frame_hash: last_hash,
                                dom_hash: String::new(),
                                diff_pct: last_diff,
                                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                                source: "x11_poll".into(),
                            };
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        ChangeResult {
            changed: changed_at.is_some(),
            frame_hash: last_hash,
            dom_hash: String::new(),
            diff_pct: last_diff,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            source: "x11_poll".into(),
        }
    }

    fn ax_snapshot(
        &self,
        window_id: &str,
        _max_items: usize,
        _include_static_text: bool,
    ) -> SnapshotResult {
        let win = self.get_window(window_id);
        SnapshotResult {
            ok: true,
            source: "linux_x11".into(),
            window_id: Some(window_id.to_string()),
            app: win.as_ref().map(|w| w.app.clone()).unwrap_or_default(),
            title: win.as_ref().map(|w| w.title.clone()).unwrap_or_default(),
            elements: vec![],
            ..Default::default()
        }
    }

    fn ax_act(
        &self,
        _window_id: &str,
        _ref_str: Option<&str>,
        _query: Option<&str>,
        _role: Option<&str>,
        action: &str,
        _text: Option<&str>,
        _clear_first: bool,
        _press_enter: bool,
        _allow_stealth: bool,
    ) -> SemanticActResult {
        SemanticActResult {
            ok: false,
            mode: "linux_x11".into(),
            action: action.into(),
            error: Some("AT-SPI semantic tree not implemented on X11; use coordinates or CDP".into()),
            ..Default::default()
        }
    }

    fn silent_click(
        &self,
        window_id: &str,
        nx: f64,
        ny: f64,
        button: &str,
        clicks: u32,
        _stealth: bool,
    ) -> Result<Value> {
        let btn_num = match button.trim().to_ascii_lowercase().as_str() {
            "middle" => 2,
            "right" => 3,
            _ => 1,
        };
        Self::send_button_to_window(window_id, nx, ny, btn_num, clicks)
    }

    fn silent_move(&self, window_id: &str, nx: f64, ny: f64) -> Result<Value> {
        let win = Self::parse_wid(window_id)?;
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let geom = conn.get_geometry(win)?.reply()?;
        let cx = ((nx.clamp(0.0, 1000.0) / 1000.0) * (geom.width as i32 - 1).max(1) as f64).round()
            as i16;
        let cy = ((ny.clamp(0.0, 1000.0) / 1000.0) * (geom.height as i32 - 1).max(1) as f64).round()
            as i16;
        let abs = conn.translate_coordinates(win, root, cx, cy)?.reply()?;
        let ev = MotionNotifyEvent {
            response_type: MOTION_NOTIFY_EVENT,
            detail: 0,
            sequence: 0,
            time: x11rb::CURRENT_TIME,
            root,
            event: win,
            child: x11rb::NONE,
            root_x: abs.dst_x,
            root_y: abs.dst_y,
            event_x: cx,
            event_y: cy,
            state: KeyButMask::default(),
            same_screen: true,
        };
        conn.send_event(true, win, EventMask::POINTER_MOTION, ev)?;
        conn.sync()?;
        Ok(json!({ "ok": true, "mode": "silent_x11_xsendevent", "client_x": cx, "client_y": cy }))
    }

    fn silent_scroll(
        &self,
        window_id: &str,
        direction: &str,
        ticks: i32,
        nx: f64,
        ny: f64,
    ) -> Result<Value> {
        let btn = match direction.trim().to_ascii_lowercase().as_str() {
            "up" => 4,
            "left" => 6,
            "right" => 7,
            _ => 5,
        };
        for _ in 0..ticks.abs().clamp(1, 20) {
            let _ = Self::send_button_to_window(window_id, nx, ny, btn, 1);
        }
        Ok(json!({ "ok": true, "mode": "silent_x11_xsendevent", "direction": direction, "ticks": ticks }))
    }

    fn silent_drag(
        &self,
        window_id: &str,
        sx: f64,
        sy: f64,
        ex: f64,
        ey: f64,
    ) -> Result<Value> {
        Self::send_button_to_window(window_id, sx, sy, 1, 1)?;
        self.silent_move(window_id, ex, ey)?;
        Ok(json!({ "ok": true, "mode": "silent_x11_xsendevent" }))
    }

    fn silent_key(
        &self,
        window_id: &str,
        keys: &str,
        _nx: f64,
        _ny: f64,
        _stealth: bool,
    ) -> Result<Value> {
        let win = Self::parse_wid(window_id)?;
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        Self::send_keys_to_window(&conn, root, win, keys)
    }

    fn silent_type(
        &self,
        window_id: &str,
        text: &str,
        nx: Option<f64>,
        ny: Option<f64>,
        clear_first: bool,
        press_enter: bool,
        stealth: bool,
    ) -> Result<Value> {
        if let (Some(x), Some(y)) = (nx, ny) {
            self.silent_click(window_id, x, y, "left", 1, stealth)?;
            thread::sleep(Duration::from_millis(20));
        }
        if clear_first {
            let _ = self.silent_key(window_id, "ctrl+a", 500.0, 500.0, stealth);
            let _ = self.silent_key(window_id, "backspace", 500.0, 500.0, stealth);
        }
        for ch in text.chars() {
            let token = if ch == '\n' {
                "enter".to_string()
            } else if ch == ' ' {
                "space".to_string()
            } else if ch.is_ascii_uppercase() {
                format!("shift+{}", ch.to_ascii_lowercase())
            } else {
                ch.to_string()
            };
            let _ = self.silent_key(window_id, &token, 500.0, 500.0, stealth);
        }
        if press_enter {
            let _ = self.silent_key(window_id, "enter", 500.0, 500.0, stealth);
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_x11_xsendevent",
            "typed_length": text.chars().count(),
        }))
    }

    fn list_monitors(&self) -> Vec<MonitorGeometry> {
        let Ok((conn, screen_num)) = Self::connect() else {
            return vec![];
        };
        let s = &conn.setup().roots[screen_num];
        vec![MonitorGeometry {
            index: 1,
            left: 0,
            top: 0,
            width: s.width_in_pixels as i32,
            height: s.height_in_pixels as i32,
            logical_left: 0.0,
            logical_top: 0.0,
            logical_width: s.width_in_pixels as f64,
            logical_height: s.height_in_pixels as f64,
            scale_x: 1.0,
            scale_y: 1.0,
        }]
    }

    fn cursor_pos(&self) -> (i32, i32) {
        let Ok((conn, screen_num)) = Self::connect() else {
            return (0, 0);
        };
        let root = conn.setup().roots[screen_num].root;
        let Ok(cookie) = conn.query_pointer(root) else {
            return (0, 0);
        };
        match cookie.reply() {
            Ok(rep) => (rep.root_x as i32, rep.root_y as i32),
            Err(_) => (0, 0),
        }
    }

    fn fg_click(&self, x: f64, y: f64, button: &str, clicks: u32) -> Result<Value> {
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x.round() as i16, y.round() as i16)?;
        conn.sync()?;
        let focus = conn.get_input_focus()?.reply()?.focus;
        let target = if focus > 1 { focus } else { root };
        let geom = conn.get_geometry(target)?.reply()?;
        let nx = (x / (geom.width as f64).max(1.0) * 1000.0).clamp(0.0, 1000.0);
        let ny = (y / (geom.height as f64).max(1.0) * 1000.0).clamp(0.0, 1000.0);
        self.silent_click(&target.to_string(), nx, ny, button, clicks, false)
    }

    fn fg_move(&self, x: f64, y: f64) -> Result<Value> {
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x.round() as i16, y.round() as i16)?;
        conn.sync()?;
        Ok(json!({ "ok": true, "mode": "fg_x11", "x": x, "y": y }))
    }

    fn fg_scroll(&self, x: f64, y: f64, direction: &str, ticks: i32) -> Result<Value> {
        let _ = self.fg_move(x, y);
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let focus = conn.get_input_focus()?.reply()?.focus;
        let target = if focus > 1 { focus } else { root };
        self.silent_scroll(&target.to_string(), direction, ticks, 500.0, 500.0)
    }

    fn fg_drag(&self, sx: f64, sy: f64, ex: f64, ey: f64) -> Result<Value> {
        let _ = self.fg_move(sx, sy);
        let _ = self.fg_move(ex, ey);
        Ok(json!({ "ok": true, "mode": "fg_x11" }))
    }

    fn fg_key(&self, keys: &str) -> Result<Value> {
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let focus = conn.get_input_focus()?.reply()?.focus;
        let target = if focus > 1 { focus } else { root };
        Self::send_keys_to_window(&conn, root, target, keys)
    }

    fn fg_type(&self, text: &str, clear_first: bool, press_enter: bool) -> Result<Value> {
        let (conn, screen_num) = Self::connect()?;
        let root = conn.setup().roots[screen_num].root;
        let focus = conn.get_input_focus()?.reply()?.focus;
        let target = if focus > 1 { focus } else { root };
        self.silent_type(
            &target.to_string(),
            text,
            None,
            None,
            clear_first,
            press_enter,
            false,
        )
    }

    fn check_global_stop_hotkey(&self) -> bool {
        false
    }

    fn permissions_status(&self) -> Value {
        let ok = Self::connect().is_ok();
        json!({
            "platform": "linux",
            "backend": self.name(),
            "sc_access": ok,
            "ax_access": ok,
        })
    }

    fn run_hud_daemon(&self, _port: u16, _demo: bool) -> i32 {
        0
    }
}
