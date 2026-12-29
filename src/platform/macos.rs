use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int};
use std::ptr;
use std::sync::RwLock;

use anyhow::{anyhow, Result};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::platform::PlatformBackend;
use crate::types::{
    now_unix_secs, CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult, MonitorGeometry,
    SemanticActResult, SnapshotResult, UiElementInfo, WindowInfo,
};

// ============================================================================
// C-FFI Bindings to Statically Linked `macos_pal` Objective-C ARC Library
// ============================================================================

#[repr(C)]
struct AgyCaptureOptions {
    window_id: u32,
    monitor: u32,
    max_dim: u32,
    quality: c_double,
    draw_grid: bool,
    draw_cursor: bool,
    cursor_x: i32,
    cursor_y: i32,
    is_silent: bool,
    has_marker: bool,
    marker_x: i32,
    marker_y: i32,
    has_crop: bool,
    crop: [c_double; 4],
    if_changed_since_hash: *const c_char,
}

#[repr(C)]
struct AgyCaptureResult {
    ok: bool,
    unchanged: bool,
    jpeg_data: *mut u8,
    jpeg_len: usize,
    image_width: u32,
    image_height: u32,
    logical_width: u32,
    logical_height: u32,
    capture_ms: c_double,
    frame_hash: [c_char; 32],
    source: [c_char; 32],
    tiles: [u8; 144],
    has_tiles: bool,
    error: *mut c_char,
}

impl Default for AgyCaptureResult {
    fn default() -> Self {
        Self {
            ok: false,
            unchanged: false,
            jpeg_data: ptr::null_mut(),
            jpeg_len: 0,
            image_width: 0,
            image_height: 0,
            logical_width: 0,
            logical_height: 0,
            capture_ms: 0.0,
            frame_hash: [0; 32],
            source: [0; 32],
            tiles: [0; 144],
            has_tiles: false,
            error: ptr::null_mut(),
        }
    }
}

impl Drop for AgyCaptureResult {
    fn drop(&mut self) {
        unsafe {
            if !self.jpeg_data.is_null() {
                agy_free_buf(self.jpeg_data);
                self.jpeg_data = ptr::null_mut();
            }
            if !self.error.is_null() {
                agy_free_str(self.error);
                self.error = ptr::null_mut();
            }
        }
    }
}

extern "C" {
    fn agy_pal_init();
    fn agy_pal_shutdown();
    fn agy_free_str(ptr: *mut c_char);
    fn agy_free_buf(ptr: *mut u8);

    fn agy_list_windows_json() -> *mut c_char;
    fn agy_get_window_json(window_id: u32) -> *mut c_char;
    fn agy_set_visibility(pid: i32, window_id: u32, watch: bool) -> bool;

    fn agy_warm_stream(window_id: u32, monitor: u32) -> bool;
    fn agy_capture(opts: *const AgyCaptureOptions, out_res: *mut AgyCaptureResult);
    fn agy_frame_sig_json(window_id: u32, monitor: u32) -> *mut c_char;
    fn agy_wait_change_json(
        window_id: u32,
        monitor: u32,
        baseline_hash: *const c_char,
        baseline_tiles: *const u8,
        baseline_tiles_len: usize,
        timeout_ms: c_double,
        min_change_pct: c_double,
        settle_ms: c_double,
    ) -> *mut c_char;

    fn agy_ax_snapshot_json(
        pid: i32,
        window_id: u32,
        has_bounds: bool,
        bx: c_double,
        by: c_double,
        bw: c_double,
        bh: c_double,
        max_items: i32,
        include_static_text: bool,
        max_depth: i32,
        ocr_fallback: bool,
    ) -> *mut c_char;

    fn agy_ax_act_json(
        pid: i32,
        window_id: u32,
        has_bounds: bool,
        bx: c_double,
        by: c_double,
        bw: c_double,
        bh: c_double,
        ref_str: *const c_char,
        query: *const c_char,
        role_filter: *const c_char,
        action: *const c_char,
        text: *const c_char,
        clear_first: bool,
        press_enter: bool,
        allow_stealth_fallback: bool,
    ) -> *mut c_char;

    fn agy_silent_click(
        pid: i32,
        window_id: u32,
        screen_x: c_double,
        screen_y: c_double,
        button: *const c_char,
        clicks: i32,
        stealth: bool,
    ) -> bool;
    fn agy_silent_move(pid: i32, screen_x: c_double, screen_y: c_double) -> bool;
    fn agy_silent_scroll(pid: i32, direction: *const c_char, ticks: i32) -> bool;
    fn agy_silent_drag(
        pid: i32,
        x1: c_double,
        y1: c_double,
        x2: c_double,
        y2: c_double,
    ) -> bool;
    fn agy_silent_key(pid: i32, window_id: u32, keys: *const c_char, stealth: bool) -> bool;
    fn agy_silent_type(
        pid: i32,
        window_id: u32,
        has_xy: bool,
        screen_x: c_double,
        screen_y: c_double,
        text: *const c_char,
        clear_first: bool,
        press_enter: bool,
        stealth: bool,
    ) -> bool;

    fn agy_list_monitors_json() -> *mut c_char;
    fn agy_cursor_pos(out_x: *mut i32, out_y: *mut i32);
    fn agy_fg_click(x: c_double, y: c_double, button: *const c_char, clicks: i32) -> bool;
    fn agy_fg_move(x: c_double, y: c_double) -> bool;
    fn agy_fg_scroll(x: c_double, y: c_double, direction: *const c_char, ticks: i32) -> bool;
    fn agy_fg_drag(sx: c_double, sy: c_double, ex: c_double, ey: c_double) -> bool;
    fn agy_fg_key(keys: *const c_char) -> bool;
    fn agy_fg_type(text: *const c_char, clear_first: bool, press_enter: bool) -> bool;

    fn agy_check_global_stop_hotkey() -> bool;
    fn agy_permissions_status_json() -> *mut c_char;
    fn agy_run_hud_daemon(port: u16, demo: c_int) -> i32;
}

// ============================================================================
// Safe FFI Helpers
// ============================================================================

/// Take ownership of a heap-allocated C string from Obj-C, copy to Rust String, and free.
unsafe fn take_owned_cstr(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    agy_free_str(ptr);
    Some(s)
}

fn fixed_cstr_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn to_cstring_lossy(s: &str) -> CString {
    CString::new(s).unwrap_or_else(|_| CString::new(s.replace('\0', "")).unwrap())
}

fn parse_window_id(window_id: &str) -> Option<u32> {
    window_id.trim().parse::<u32>().ok().filter(|&v| v > 0)
}

fn norm_to_window_screen(win: &WindowInfo, nx: f64, ny: f64) -> (f64, f64) {
    let w = (win.width.max(1) - 1).max(1) as f64;
    let h = (win.height.max(1) - 1).max(1) as f64;
    let sx = win.left as f64 + (nx.clamp(0.0, 1000.0) / 1000.0) * w;
    let sy = win.top as f64 + (ny.clamp(0.0, 1000.0) / 1000.0) * h;
    (sx, sy)
}

// ============================================================================
// Internal JSON Deserialization Helpers
// ============================================================================

#[derive(Debug, Deserialize)]
struct FrameSigWire {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    frame_hash: String,
    #[serde(default)]
    tiles: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct WaitChangeWire {
    #[serde(default)]
    changed: bool,
    #[serde(default)]
    elapsed_ms: f64,
    #[serde(default)]
    frame_hash: String,
    #[serde(default)]
    diff_pct: f64,
    #[serde(default)]
    source: String,
}

#[derive(Debug, Deserialize)]
struct AxSnapshotWire {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    source: String,
    #[serde(default)]
    window_title: String,
    #[serde(default)]
    ax_hash: String,
    #[serde(default)]
    frame_hash: String,
    #[serde(default)]
    focused_ref: String,
    #[serde(default)]
    ocr_used: bool,
    #[serde(default)]
    ocr_cached: bool,
    #[serde(default)]
    elapsed_ms: f64,
    #[serde(default)]
    elements: Vec<UiElementInfo>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AxActWire {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    matched_ref: Option<String>,
    #[serde(default)]
    matched_name: Option<String>,
    #[serde(default)]
    matched_role: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    stealth_used: bool,
    #[serde(default)]
    elapsed_ms: f64,
    #[serde(default)]
    error: Option<String>,
}

// ============================================================================
// MacosBackend Implementation
// ============================================================================

/// In-process native macOS PlatformBackend (ScreenCaptureKit + AXUIElement + Vision OCR Rev2 + Dynamic Island HUD).
pub struct MacosBackend {
    /// Lightweight cache of window titles keyed by CGWindowID so hot capture (<4ms) never hits CGWindowList.
    title_cache: RwLock<HashMap<u32, String>>,
}

impl MacosBackend {
    pub fn new() -> Self {
        unsafe {
            agy_pal_init();
        }
        Self {
            title_cache: RwLock::new(HashMap::new()),
        }
    }

    fn cache_window_title(&self, wid: u32, title: &str) {
        if wid == 0 || title.is_empty() {
            return;
        }
        if let Ok(mut map) = self.title_cache.write() {
            if map.len() > 256 {
                map.clear();
            }
            map.insert(wid, title.to_string());
        }
    }

    fn cached_title(&self, wid: u32) -> String {
        if wid == 0 {
            return String::new();
        }
        self.title_cache
            .read()
            .ok()
            .and_then(|m| m.get(&wid).cloned())
            .unwrap_or_default()
    }
}

impl Default for MacosBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MacosBackend {
    fn drop(&mut self) {
        unsafe {
            agy_pal_shutdown();
        }
    }
}

impl PlatformBackend for MacosBackend {
    fn name(&self) -> &'static str {
        "macos"
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        let raw = unsafe { take_owned_cstr(agy_list_windows_json()) };
        let Some(json_str) = raw else {
            return vec![];
        };
        let wins: Vec<WindowInfo> = serde_json::from_str(&json_str).unwrap_or_default();
        if let Ok(mut map) = self.title_cache.write() {
            for w in &wins {
                if let Some(wid) = parse_window_id(&w.window_id) {
                    map.insert(wid, w.title.clone());
                }
            }
        }
        wins
    }

    fn get_window(&self, window_id: &str) -> Option<WindowInfo> {
        let wid = parse_window_id(window_id)?;
        let raw = unsafe { take_owned_cstr(agy_get_window_json(wid)) }?;
        let win: WindowInfo = serde_json::from_str(&raw).ok()?;
        self.cache_window_title(wid, &win.title);
        Some(win)
    }

    fn set_visibility(&self, window_id: &str, watch: bool) -> bool {
        let Some(win) = self.get_window(window_id) else {
            return false;
        };
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        unsafe { agy_set_visibility(win.pid as i32, wid, watch) }
    }

    fn warm_stream(&self, window_id: Option<&str>, monitor: u32) -> bool {
        let wid = window_id.and_then(parse_window_id).unwrap_or(0);
        unsafe { agy_warm_stream(wid, monitor.max(1)) }
    }

    fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult> {
        let wid = opts.window_id.as_deref().and_then(parse_window_id).unwrap_or(0);
        let c_hash = opts
            .if_changed_since_hash
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(to_cstring_lossy);

        let (has_marker, marker_x, marker_y) = match opts.marker {
            Some((mx, my)) => (true, mx, my),
            None => (false, 0, 0),
        };
        let (has_crop, crop_arr) = match opts.crop {
            Some(c) => (true, c),
            None => (false, [0.0; 4]),
        };

        let c_opts = AgyCaptureOptions {
            window_id: wid,
            monitor: opts.monitor.max(1),
            max_dim: opts.max_dim,
            quality: (opts.quality as f64 / 100.0).clamp(0.35, 0.95),
            draw_grid: opts.draw_grid,
            draw_cursor: opts.draw_cursor,
            cursor_x: opts.cursor_x,
            cursor_y: opts.cursor_y,
            is_silent: opts.is_silent,
            has_marker,
            marker_x,
            marker_y,
            has_crop,
            crop: crop_arr,
            if_changed_since_hash: c_hash.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
        };

        let mut c_res = AgyCaptureResult::default();
        unsafe {
            agy_capture(&c_opts, &mut c_res);
        }

        if !c_res.ok {
            let err_msg = if !c_res.error.is_null() {
                unsafe { CStr::from_ptr(c_res.error).to_string_lossy().into_owned() }
            } else {
                "sck_capture_failed".to_string()
            };
            return Err(anyhow!("macOS native capture failed: {err_msg}"));
        }

        let jpeg_base64 = if c_res.unchanged || c_res.jpeg_data.is_null() || c_res.jpeg_len == 0 {
            String::new()
        } else {
            let slice = unsafe { std::slice::from_raw_parts(c_res.jpeg_data, c_res.jpeg_len) };
            base64::engine::general_purpose::STANDARD.encode(slice)
        };

        let frame_hash = fixed_cstr_to_string(&c_res.frame_hash);
        let source = fixed_cstr_to_string(&c_res.source);
        let window_title = self.cached_title(wid);

        Ok(CaptureResult {
            jpeg_base64,
            image_width: c_res.image_width,
            image_height: c_res.image_height,
            logical_width: c_res.logical_width,
            logical_height: c_res.logical_height,
            monitor_index: opts.monitor.max(1),
            cursor_norm_x: opts.cursor_x,
            cursor_norm_y: opts.cursor_y,
            timestamp: now_unix_secs(),
            execution_mode: if opts.is_silent {
                "silent_window".into()
            } else {
                "foreground_live".into()
            },
            window_id: opts.window_id.clone(),
            window_title,
            auth_gate: None,
            frame_hash,
            unchanged: c_res.unchanged,
            capture_ms: c_res.capture_ms,
            source,
            session_id: String::new(),
        })
    }

    fn frame_sig(&self, window_id: Option<&str>, monitor: u32) -> Option<ChangeBaseline> {
        let wid = window_id.and_then(parse_window_id).unwrap_or(0);
        let raw = unsafe { take_owned_cstr(agy_frame_sig_json(wid, monitor.max(1))) }?;
        let wire: FrameSigWire = serde_json::from_str(&raw).ok()?;
        if !wire.ok {
            return None;
        }
        Some(ChangeBaseline {
            frame_hash: wire.frame_hash,
            tiles: wire.tiles,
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
        let wid = window_id.and_then(parse_window_id).unwrap_or(0);
        let c_hash = to_cstring_lossy(&baseline.frame_hash);
        let (tiles_ptr, tiles_len) = if baseline.tiles.len() == 144 {
            (baseline.tiles.as_ptr(), baseline.tiles.len())
        } else {
            (ptr::null(), 0)
        };

        let raw = unsafe {
            take_owned_cstr(agy_wait_change_json(
                wid,
                monitor.max(1),
                c_hash.as_ptr(),
                tiles_ptr,
                tiles_len,
                timeout_ms,
                0.5,
                settle_ms,
            ))
        };

        if let Some(json_str) = raw {
            if let Ok(w) = serde_json::from_str::<WaitChangeWire>(&json_str) {
                return ChangeResult {
                    changed: w.changed,
                    frame_hash: w.frame_hash,
                    dom_hash: String::new(),
                    diff_pct: w.diff_pct,
                    elapsed_ms: w.elapsed_ms,
                    source: if w.source.is_empty() {
                        "sck_stream".into()
                    } else {
                        w.source
                    },
                };
            }
        }

        ChangeResult {
            changed: false,
            frame_hash: baseline.frame_hash.clone(),
            dom_hash: String::new(),
            diff_pct: 0.0,
            elapsed_ms: 0.0,
            source: "sck_stream".into(),
        }
    }

    fn ax_snapshot(
        &self,
        window_id: &str,
        max_items: usize,
        include_static_text: bool,
    ) -> SnapshotResult {
        let Some(win) = self.get_window(window_id) else {
            return SnapshotResult {
                ok: false,
                source: "macos_ax".into(),
                window_id: Some(window_id.to_string()),
                error: Some(format!("Window not found: {window_id}")),
                ..Default::default()
            };
        };
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        let raw = unsafe {
            take_owned_cstr(agy_ax_snapshot_json(
                win.pid as i32,
                wid,
                true,
                win.left as f64,
                win.top as f64,
                win.width as f64,
                win.height as f64,
                max_items.clamp(1, 120) as i32,
                include_static_text,
                18,
                true,
            ))
        };

        let Some(json_str) = raw else {
            return SnapshotResult {
                ok: false,
                source: "macos_ax".into(),
                window_id: Some(win.window_id),
                app: win.app,
                title: win.title,
                error: Some("ax_snapshot returned null".into()),
                ..Default::default()
            };
        };

        match serde_json::from_str::<AxSnapshotWire>(&json_str) {
            Ok(mut w) => {
                for el in &mut w.elements {
                    el.ensure_ref();
                }
                SnapshotResult {
                    ok: w.ok,
                    source: if w.source.is_empty() {
                        "macos_ax".into()
                    } else {
                        w.source
                    },
                    session_id: String::new(),
                    window_id: Some(win.window_id),
                    app: win.app,
                    title: if w.window_title.is_empty() {
                        win.title
                    } else {
                        w.window_title
                    },
                    url: String::new(),
                    dom_hash: w.ax_hash,
                    frame_hash: w.frame_hash,
                    focused_ref: if w.focused_ref.is_empty() {
                        None
                    } else {
                        Some(w.focused_ref)
                    },
                    auth_gate: None,
                    elements: w.elements,
                    elapsed_ms: w.elapsed_ms,
                    ocr_used: w.ocr_used,
                    ocr_cached: w.ocr_cached,
                    error: w.error,
                }
            }
            Err(e) => SnapshotResult {
                ok: false,
                source: "macos_ax".into(),
                window_id: Some(win.window_id),
                app: win.app,
                title: win.title,
                error: Some(format!("ax_snapshot parse error: {e}")),
                ..Default::default()
            },
        }
    }

    fn ax_act(
        &self,
        window_id: &str,
        ref_str: Option<&str>,
        query: Option<&str>,
        role: Option<&str>,
        action: &str,
        text: Option<&str>,
        clear_first: bool,
        press_enter: bool,
        allow_stealth: bool,
    ) -> SemanticActResult {
        let Some(win) = self.get_window(window_id) else {
            return SemanticActResult {
                ok: false,
                mode: "ax_window_not_found".into(),
                action: action.to_string(),
                error: Some(format!("Window not found: {window_id}")),
                ..Default::default()
            };
        };
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        let c_ref = ref_str.map(to_cstring_lossy);
        let c_query = query.map(to_cstring_lossy);
        let c_role = role.map(to_cstring_lossy);
        let c_action = to_cstring_lossy(action);
        let c_text = text.map(to_cstring_lossy);

        let raw = unsafe {
            take_owned_cstr(agy_ax_act_json(
                win.pid as i32,
                wid,
                true,
                win.left as f64,
                win.top as f64,
                win.width as f64,
                win.height as f64,
                c_ref.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_query.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_role.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_action.as_ptr(),
                c_text.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                clear_first,
                press_enter,
                allow_stealth,
            ))
        };

        let Some(json_str) = raw else {
            return SemanticActResult {
                ok: false,
                mode: "ax_error".into(),
                action: action.to_string(),
                error: Some("ax_act returned null".into()),
                ..Default::default()
            };
        };

        match serde_json::from_str::<AxActWire>(&json_str) {
            Ok(w) => SemanticActResult {
                ok: w.ok,
                mode: w.mode,
                action: if w.action.is_empty() {
                    action.to_string()
                } else {
                    w.action
                },
                matched_ref: w.matched_ref.filter(|s| !s.is_empty()),
                matched_name: w.matched_name.filter(|s| !s.is_empty()),
                matched_role: w.matched_role.filter(|s| !s.is_empty()),
                x: w.x,
                y: w.y,
                stealth_used: w.stealth_used,
                elapsed_ms: w.elapsed_ms,
                error: w.error,
                detail: w.source.map(|src| json!({ "source": src })),
            },
            Err(e) => SemanticActResult {
                ok: false,
                mode: "ax_parse_error".into(),
                action: action.to_string(),
                error: Some(format!("ax_act parse error: {e}")),
                ..Default::default()
            },
        }
    }

    fn silent_click(
        &self,
        window_id: &str,
        nx: f64,
        ny: f64,
        button: &str,
        clicks: u32,
        stealth: bool,
    ) -> Result<Value> {
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        let (sx, sy) = norm_to_window_screen(&win, nx, ny);
        let c_btn = to_cstring_lossy(button);
        let ok = unsafe {
            agy_silent_click(
                win.pid as i32,
                wid,
                sx,
                sy,
                c_btn.as_ptr(),
                clicks.clamp(1, 3) as i32,
                stealth,
            )
        };
        Ok(json!({
            "ok": ok,
            "mode": if stealth { "stealth_click" } else { "silent_macos_pid" },
            "window_id": win.window_id,
            "screen_x": sx.round() as i32,
            "screen_y": sy.round() as i32,
            "button": button,
            "clicks": clicks,
        }))
    }

    fn silent_move(&self, window_id: &str, nx: f64, ny: f64) -> Result<Value> {
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let (sx, sy) = norm_to_window_screen(&win, nx, ny);
        let ok = unsafe { agy_silent_move(win.pid as i32, sx, sy) };
        Ok(json!({
            "ok": ok,
            "mode": "silent_macos_pid",
            "window_id": win.window_id,
            "screen_x": sx.round() as i32,
            "screen_y": sy.round() as i32,
        }))
    }

    fn silent_scroll(
        &self,
        window_id: &str,
        direction: &str,
        ticks: i32,
        nx: f64,
        ny: f64,
    ) -> Result<Value> {
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let (sx, sy) = norm_to_window_screen(&win, nx, ny);
        let c_dir = to_cstring_lossy(direction);
        let ok = unsafe {
            agy_silent_move(win.pid as i32, sx, sy);
            agy_silent_scroll(win.pid as i32, c_dir.as_ptr(), ticks)
        };
        Ok(json!({
            "ok": ok,
            "mode": "silent_macos_pid",
            "window_id": win.window_id,
            "direction": direction,
            "ticks": ticks,
        }))
    }

    fn silent_drag(
        &self,
        window_id: &str,
        sx: f64,
        sy: f64,
        ex: f64,
        ey: f64,
    ) -> Result<Value> {
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let (x1, y1) = norm_to_window_screen(&win, sx, sy);
        let (x2, y2) = norm_to_window_screen(&win, ex, ey);
        let ok = unsafe { agy_silent_drag(win.pid as i32, x1, y1, x2, y2) };
        Ok(json!({
            "ok": ok,
            "mode": "silent_macos_pid",
            "window_id": win.window_id,
        }))
    }

    fn silent_key(
        &self,
        window_id: &str,
        keys: &str,
        _nx: f64,
        _ny: f64,
        stealth: bool,
    ) -> Result<Value> {
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        let c_keys = to_cstring_lossy(keys);
        let ok = unsafe { agy_silent_key(win.pid as i32, wid, c_keys.as_ptr(), stealth) };
        Ok(json!({
            "ok": ok,
            "mode": if stealth { "stealth_key" } else { "silent_macos_pid" },
            "window_id": win.window_id,
            "keys": keys,
        }))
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
        let win = self
            .get_window(window_id)
            .ok_or_else(|| anyhow!("Window not found: {window_id}"))?;
        let wid = parse_window_id(&win.window_id).unwrap_or(0);
        let (has_xy, sx, sy) = match (nx, ny) {
            (Some(x), Some(y)) => {
                let (px, py) = norm_to_window_screen(&win, x, y);
                (true, px, py)
            }
            _ => (false, 0.0, 0.0),
        };
        let c_text = to_cstring_lossy(text);
        let ok = unsafe {
            agy_silent_type(
                win.pid as i32,
                wid,
                has_xy,
                sx,
                sy,
                c_text.as_ptr(),
                clear_first,
                press_enter,
                stealth,
            )
        };
        Ok(json!({
            "ok": ok,
            "mode": if stealth { "stealth_type" } else { "silent_macos_unicode" },
            "window_id": win.window_id,
            "typed_length": text.chars().count(),
        }))
    }

    fn list_monitors(&self) -> Vec<MonitorGeometry> {
        let raw = unsafe { take_owned_cstr(agy_list_monitors_json()) };
        let Some(json_str) = raw else {
            return vec![];
        };
        serde_json::from_str(&json_str).unwrap_or_default()
    }

    fn cursor_pos(&self) -> (i32, i32) {
        let mut x: i32 = 0;
        let mut y: i32 = 0;
        unsafe {
            agy_cursor_pos(&mut x, &mut y);
        }
        (x, y)
    }

    fn fg_click(&self, x: f64, y: f64, button: &str, clicks: u32) -> Result<Value> {
        let c_btn = to_cstring_lossy(button);
        let ok = unsafe { agy_fg_click(x, y, c_btn.as_ptr(), clicks.clamp(1, 3) as i32) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
            "x": x.round() as i32,
            "y": y.round() as i32,
            "button": button,
            "clicks": clicks,
        }))
    }

    fn fg_move(&self, x: f64, y: f64) -> Result<Value> {
        let ok = unsafe { agy_fg_move(x, y) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
            "x": x.round() as i32,
            "y": y.round() as i32,
        }))
    }

    fn fg_scroll(&self, x: f64, y: f64, direction: &str, ticks: i32) -> Result<Value> {
        let c_dir = to_cstring_lossy(direction);
        let ok = unsafe { agy_fg_scroll(x, y, c_dir.as_ptr(), ticks) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
            "direction": direction,
            "ticks": ticks,
        }))
    }

    fn fg_drag(&self, sx: f64, sy: f64, ex: f64, ey: f64) -> Result<Value> {
        let ok = unsafe { agy_fg_drag(sx, sy, ex, ey) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
        }))
    }

    fn fg_key(&self, keys: &str) -> Result<Value> {
        let c_keys = to_cstring_lossy(keys);
        let ok = unsafe { agy_fg_key(c_keys.as_ptr()) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
            "keys": keys,
        }))
    }

    fn fg_type(&self, text: &str, clear_first: bool, press_enter: bool) -> Result<Value> {
        let c_text = to_cstring_lossy(text);
        let ok = unsafe { agy_fg_type(c_text.as_ptr(), clear_first, press_enter) };
        Ok(json!({
            "ok": ok,
            "mode": "foreground_macos_hid",
            "typed_length": text.chars().count(),
        }))
    }

    fn check_global_stop_hotkey(&self) -> bool {
        unsafe { agy_check_global_stop_hotkey() }
    }

    fn permissions_status(&self) -> Value {
        let raw = unsafe { take_owned_cstr(agy_permissions_status_json()) };
        raw.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "platform": "macos", "ok": false }))
    }

    fn run_hud_daemon(&self, port: u16, demo: bool) -> i32 {
        unsafe { agy_run_hud_daemon(port, if demo { 1 } else { 0 }) }
    }
}
