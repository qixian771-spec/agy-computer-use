use std::io::Cursor;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{Rgb, RgbImage};
use serde_json::Value;

use crate::types::{
    now_unix_secs, CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult, MonitorGeometry,
    SemanticActResult, SnapshotResult, WindowInfo,
};

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

/// Unified cross-platform desktop & native OS backend trait.
///
/// All methods are synchronous and designed to be called inside `tokio::task::spawn_blocking`
/// from the async `DesktopEngine` so Tokio worker threads never block.
///
/// Coordinate conventions:
/// - `silent_*` methods take normalized `0.0..=1000.0` coordinates relative to the target window.
/// - `fg_*` methods take desktop logical pixel coordinates `(x, y)` matching `MonitorGeometry::logical_*`.
pub trait PlatformBackend: Send + Sync {
    fn name(&self) -> &'static str;

    // Window inventory & visibility
    fn list_windows(&self) -> Vec<WindowInfo>;
    fn get_window(&self, window_id: &str) -> Option<WindowInfo>;
    fn set_visibility(&self, window_id: &str, watch: bool) -> bool;

    // High-speed capture & change detection
    fn warm_stream(&self, window_id: Option<&str>, monitor: u32) -> bool;
    fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult>;
    fn frame_sig(&self, window_id: Option<&str>, monitor: u32) -> Option<ChangeBaseline>;
    fn wait_change(
        &self,
        window_id: Option<&str>,
        monitor: u32,
        baseline: &ChangeBaseline,
        timeout_ms: f64,
        settle_ms: f64,
    ) -> ChangeResult;

    // Native semantic Accessibility + OCR tree & actions
    fn ax_snapshot(
        &self,
        window_id: &str,
        max_items: usize,
        include_static_text: bool,
    ) -> SnapshotResult;

    #[allow(clippy::too_many_arguments)]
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
    ) -> SemanticActResult;

    // Silent per-window background input (0..1000 normalized coordinates)
    fn silent_click(
        &self,
        window_id: &str,
        nx: f64,
        ny: f64,
        button: &str,
        clicks: u32,
        stealth: bool,
    ) -> Result<Value>;
    fn silent_move(&self, window_id: &str, nx: f64, ny: f64) -> Result<Value>;
    fn silent_scroll(
        &self,
        window_id: &str,
        direction: &str,
        ticks: i32,
        nx: f64,
        ny: f64,
    ) -> Result<Value>;
    fn silent_drag(
        &self,
        window_id: &str,
        sx: f64,
        sy: f64,
        ex: f64,
        ey: f64,
    ) -> Result<Value>;
    fn silent_key(
        &self,
        window_id: &str,
        keys: &str,
        nx: f64,
        ny: f64,
        stealth: bool,
    ) -> Result<Value>;
    #[allow(clippy::too_many_arguments)]
    fn silent_type(
        &self,
        window_id: &str,
        text: &str,
        nx: Option<f64>,
        ny: Option<f64>,
        clear_first: bool,
        press_enter: bool,
        stealth: bool,
    ) -> Result<Value>;

    // Displays, cursor & foreground desktop HID input (logical desktop pixels)
    fn list_monitors(&self) -> Vec<MonitorGeometry>;
    fn cursor_pos(&self) -> (i32, i32);
    fn fg_click(&self, x: f64, y: f64, button: &str, clicks: u32) -> Result<Value>;
    fn fg_move(&self, x: f64, y: f64) -> Result<Value>;
    fn fg_scroll(&self, x: f64, y: f64, direction: &str, ticks: i32) -> Result<Value>;
    fn fg_drag(&self, sx: f64, sy: f64, ex: f64, ey: f64) -> Result<Value>;
    fn fg_key(&self, keys: &str) -> Result<Value>;
    fn fg_type(&self, text: &str, clear_first: bool, press_enter: bool) -> Result<Value>;

    // Safety, permissions & in-process HUD daemon
    fn check_global_stop_hotkey(&self) -> bool;
    fn permissions_status(&self) -> Value;
    fn run_hud_daemon(&self, port: u16, demo: bool) -> i32;
}

/// Construct the active OS `PlatformBackend`.
pub fn create_platform_backend() -> Arc<dyn PlatformBackend> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacosBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(linux::LinuxBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Arc::new(StubBackend)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
struct StubBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
impl PlatformBackend for StubBackend {
    fn name(&self) -> &'static str {
        "stub"
    }
    fn list_windows(&self) -> Vec<WindowInfo> {
        vec![]
    }
    fn get_window(&self, _window_id: &str) -> Option<WindowInfo> {
        None
    }
    fn set_visibility(&self, _window_id: &str, _watch: bool) -> bool {
        false
    }
    fn warm_stream(&self, _window_id: Option<&str>, _monitor: u32) -> bool {
        false
    }
    fn capture(&self, _opts: &CaptureOptions) -> Result<CaptureResult> {
        anyhow::bail!("Unsupported platform")
    }
    fn frame_sig(&self, _window_id: Option<&str>, _monitor: u32) -> Option<ChangeBaseline> {
        None
    }
    fn wait_change(
        &self,
        _window_id: Option<&str>,
        _monitor: u32,
        baseline: &ChangeBaseline,
        _timeout_ms: f64,
        _settle_ms: f64,
    ) -> ChangeResult {
        ChangeResult {
            changed: false,
            frame_hash: baseline.frame_hash.clone(),
            source: "stub".into(),
            ..Default::default()
        }
    }
    fn ax_snapshot(
        &self,
        window_id: &str,
        _max_items: usize,
        _include_static_text: bool,
    ) -> SnapshotResult {
        SnapshotResult {
            ok: false,
            source: "stub".into(),
            window_id: Some(window_id.into()),
            error: Some("Unsupported platform".into()),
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
            mode: "stub".into(),
            action: action.into(),
            error: Some("Unsupported platform".into()),
            ..Default::default()
        }
    }
    fn silent_click(
        &self,
        _window_id: &str,
        _nx: f64,
        _ny: f64,
        _button: &str,
        _clicks: u32,
        _stealth: bool,
    ) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn silent_move(&self, _window_id: &str, _nx: f64, _ny: f64) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn silent_scroll(
        &self,
        _window_id: &str,
        _direction: &str,
        _ticks: i32,
        _nx: f64,
        _ny: f64,
    ) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn silent_drag(
        &self,
        _window_id: &str,
        _sx: f64,
        _sy: f64,
        _ex: f64,
        _ey: f64,
    ) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn silent_key(
        &self,
        _window_id: &str,
        _keys: &str,
        _nx: f64,
        _ny: f64,
        _stealth: bool,
    ) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn silent_type(
        &self,
        _window_id: &str,
        _text: &str,
        _nx: Option<f64>,
        _ny: Option<f64>,
        _clear_first: bool,
        _press_enter: bool,
        _stealth: bool,
    ) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn list_monitors(&self) -> Vec<MonitorGeometry> {
        vec![]
    }
    fn cursor_pos(&self) -> (i32, i32) {
        (0, 0)
    }
    fn fg_click(&self, _x: f64, _y: f64, _button: &str, _clicks: u32) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn fg_move(&self, _x: f64, _y: f64) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn fg_scroll(&self, _x: f64, _y: f64, _direction: &str, _ticks: i32) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn fg_drag(&self, _sx: f64, _sy: f64, _ex: f64, _ey: f64) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn fg_key(&self, _keys: &str) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn fg_type(&self, _text: &str, _clear_first: bool, _press_enter: bool) -> Result<Value> {
        anyhow::bail!("Unsupported platform")
    }
    fn check_global_stop_hotkey(&self) -> bool {
        false
    }
    fn permissions_status(&self) -> Value {
        serde_json::json!({ "platform": "stub", "ok": false })
    }
    fn run_hud_daemon(&self, _port: u16, _demo: bool) -> i32 {
        0
    }
}

// =========================================================================
// Shared Pure-Rust Image Processing Helpers (Grid, Cursor, Tile Hash, JPEG)
// =========================================================================

/// Compute a 16x9 quantized luminance tile signature (144 bytes) and compact hex hash.
pub fn compute_tile_signature(img: &RgbImage) -> (String, Vec<u8>) {
    let w = img.width().max(1);
    let h = img.height().max(1);
    let mut tiles = Vec::with_capacity(144);
    let mut fnv: u64 = 0xcbf29ce484222325;

    for ty in 0..9u32 {
        let y0 = (ty * h) / 9;
        let y1 = (((ty + 1) * h) / 9).max(y0 + 1).min(h);
        for tx in 0..16u32 {
            let x0 = (tx * w) / 16;
            let x1 = (((tx + 1) * w) / 16).max(x0 + 1).min(w);
            let step_x = ((x1 - x0) / 4).max(1);
            let step_y = ((y1 - y0) / 4).max(1);
            let mut sum: u64 = 0;
            let mut cnt: u64 = 0;
            let mut y = y0;
            while y < y1 {
                let mut x = x0;
                while x < x1 {
                    let p = img.get_pixel(x, y);
                    let lum = (77u64 * p[0] as u64 + 150u64 * p[1] as u64 + 29u64 * p[2] as u64) >> 8;
                    sum += lum;
                    cnt += 1;
                    x += step_x;
                }
                y += step_y;
            }
            let avg = ((sum / cnt.max(1)) as u8) & 0xF8;
            tiles.push(avg);
            fnv ^= avg as u64;
            fnv = fnv.wrapping_mul(0x100000001b3);
        }
    }

    (format!("{fnv:016x}"), tiles)
}

/// Percentage of tiles (0.0..=100.0) whose luminance shifted by more than threshold.
pub fn tile_diff_pct(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 100.0;
    }
    let changed = a
        .iter()
        .zip(b.iter())
        .filter(|(&x, &y)| x.abs_diff(y) >= 8)
        .count();
    (changed as f64 / a.len() as f64) * 100.0
}

#[inline]
fn blend_pixel(img: &mut RgbImage, x: i32, y: i32, color: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return;
    }
    let p = img.get_pixel_mut(x as u32, y as u32);
    let inv = 1.0 - alpha;
    p[0] = (p[0] as f32 * inv + color[0] as f32 * alpha) as u8;
    p[1] = (p[1] as f32 * inv + color[1] as f32 * alpha) as u8;
    p[2] = (p[2] as f32 * inv + color[2] as f32 * alpha) as u8;
}

/// Draw a subtle 0..1000 cyan coordinate grid onto an RGB image.
pub fn draw_coord_grid(img: &mut RgbImage) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w < 16 || h < 16 {
        return;
    }
    let cyan = [0u8, 229u8, 255u8];
    for step in (100..1000).step_by(100) {
        let gx = ((step as f64 / 1000.0) * (w - 1) as f64).round() as i32;
        let gy = ((step as f64 / 1000.0) * (h - 1) as f64).round() as i32;
        let alpha = if step == 500 { 0.32 } else { 0.18 };
        for y in 0..h {
            blend_pixel(img, gx, y, cyan, alpha);
        }
        for x in 0..w {
            blend_pixel(img, x, gy, cyan, alpha);
        }
    }
}

/// Draw cursor crosshair and optional last-action marker onto an RGB image.
pub fn draw_cursor_overlay(
    img: &mut RgbImage,
    cursor_x: i32,
    cursor_y: i32,
    marker: Option<(i32, i32)>,
) {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w < 8 || h < 8 {
        return;
    }
    if let Some((mx, my)) = marker {
        let px = ((mx.clamp(0, 1000) as f64 / 1000.0) * (w - 1) as f64).round() as i32;
        let py = ((my.clamp(0, 1000) as f64 / 1000.0) * (h - 1) as f64).round() as i32;
        for d in -8..=8 {
            blend_pixel(img, px + d, py, [255, 82, 82], 0.85);
            blend_pixel(img, px, py + d, [255, 82, 82], 0.85);
        }
    }
    let cx = ((cursor_x.clamp(0, 1000) as f64 / 1000.0) * (w - 1) as f64).round() as i32;
    let cy = ((cursor_y.clamp(0, 1000) as f64 / 1000.0) * (h - 1) as f64).round() as i32;
    let ring = [255u8, 214u8, 0u8];
    for d in -10..=10 {
        blend_pixel(img, cx + d, cy, ring, 0.9);
        blend_pixel(img, cx, cy + d, ring, 0.9);
    }
    for dy in -2..=2 {
        for dx in -2..=2 {
            let x = cx + dx;
            let y = cy + dy;
            if x >= 0 && y >= 0 && x < w && y < h {
                img.put_pixel(x as u32, y as u32, Rgb([255, 64, 64]));
            }
        }
    }
}

/// Crop, resize, overlay grid/cursor, check `if_changed_since_hash`, and JPEG-encode an RGB image.
pub fn finalize_rgb_capture(
    mut img: RgbImage,
    opts: &CaptureOptions,
    logical_width: u32,
    logical_height: u32,
    window_title: String,
    source: &str,
    started: Instant,
) -> Result<CaptureResult> {
    let (frame_hash, _tiles) = compute_tile_signature(&img);
    if let Some(prev) = opts.if_changed_since_hash.as_deref() {
        if !prev.is_empty() && prev == frame_hash {
            return Ok(CaptureResult {
                jpeg_base64: String::new(),
                image_width: img.width(),
                image_height: img.height(),
                logical_width,
                logical_height,
                monitor_index: opts.monitor,
                cursor_norm_x: opts.cursor_x,
                cursor_norm_y: opts.cursor_y,
                timestamp: now_unix_secs(),
                execution_mode: if opts.is_silent {
                    "silent_window".into()
                } else {
                    "full_desktop".into()
                },
                window_id: opts.window_id.clone(),
                window_title,
                auth_gate: None,
                frame_hash,
                unchanged: true,
                capture_ms: started.elapsed().as_secs_f64() * 1000.0,
                source: source.to_string(),
                session_id: String::new(),
            });
        }
    }

    // Optional normalized ROI crop [x1, y1, x2, y2] in 0..=1000
    if let Some([x1, y1, x2, y2]) = opts.crop {
        let w = img.width() as f64;
        let h = img.height() as f64;
        let cx1 = ((x1.clamp(0.0, 1000.0) / 1000.0) * w).floor() as u32;
        let cy1 = ((y1.clamp(0.0, 1000.0) / 1000.0) * h).floor() as u32;
        let cx2 = ((x2.clamp(0.0, 1000.0) / 1000.0) * w).ceil() as u32;
        let cy2 = ((y2.clamp(0.0, 1000.0) / 1000.0) * h).ceil() as u32;
        let cw = cx2.saturating_sub(cx1).max(4).min(img.width().saturating_sub(cx1));
        let ch = cy2.saturating_sub(cy1).max(4).min(img.height().saturating_sub(cy1));
        if cw >= 4 && ch >= 4 {
            img = image::imageops::crop_imm(&img, cx1, cy1, cw, ch).to_image();
        }
    }

    // Scale down to max_dim preserving aspect ratio
    let max_dim = opts.max_dim.max(128);
    let longest = img.width().max(img.height());
    if longest > max_dim {
        let scale = max_dim as f64 / longest as f64;
        let nw = ((img.width() as f64 * scale).round() as u32).max(1);
        let nh = ((img.height() as f64 * scale).round() as u32).max(1);
        img = image::imageops::resize(&img, nw, nh, FilterType::Triangle);
    }

    if opts.draw_grid && opts.crop.is_none() {
        draw_coord_grid(&mut img);
    }
    if opts.draw_cursor && opts.crop.is_none() {
        draw_cursor_overlay(&mut img, opts.cursor_x, opts.cursor_y, opts.marker);
    }

    let out_w = img.width();
    let out_h = img.height();
    let mut jpeg_buf = Vec::with_capacity((out_w * out_h / 6) as usize);
    let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg_buf), opts.quality.clamp(10, 98));
    encoder.encode(img.as_raw(), out_w, out_h, image::ExtendedColorType::Rgb8)?;
    let jpeg_base64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_buf);

    Ok(CaptureResult {
        jpeg_base64,
        image_width: out_w,
        image_height: out_h,
        logical_width,
        logical_height,
        monitor_index: opts.monitor,
        cursor_norm_x: opts.cursor_x,
        cursor_norm_y: opts.cursor_y,
        timestamp: now_unix_secs(),
        execution_mode: if opts.is_silent {
            "silent_window".into()
        } else {
            "full_desktop".into()
        },
        window_id: opts.window_id.clone(),
        window_title,
        auth_gate: None,
        frame_hash,
        unchanged: false,
        capture_ms: started.elapsed().as_secs_f64() * 1000.0,
        source: source.to_string(),
        session_id: String::new(),
    })
}
