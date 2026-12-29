#![cfg(target_os = "windows")]

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use image::RgbImage;
use serde_json::{json, Value};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, GetWindowDC, ReleaseDC,
    ScreenToClient, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC,
    HMONITOR, MONITORINFO, SRCCOPY,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChildWindowFromPointEx, EnumChildWindows, EnumWindows, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
    SetForegroundWindow, SetWindowPos, ShowWindow, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE,
    CWP_SKIPTRANSPARENT, HWND_BOTTOM, HWND_TOP, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, WM_ACTIVATE, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::platform::{
    compute_tile_signature, finalize_rgb_capture, tile_diff_pct, PlatformBackend,
};
use crate::types::{
    now_unix_secs, CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult, MonitorGeometry,
    SemanticActResult, SnapshotResult, UiElementInfo, WindowInfo,
};

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, n_flags: u32) -> BOOL;
}

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const MK_LBUTTON: usize = 0x0001;
const MK_RBUTTON: usize = 0x0002;
const MK_MBUTTON: usize = 0x0010;

pub struct WindowsBackend;

impl WindowsBackend {
    pub fn new() -> Self {
        Self
    }

    #[inline]
    fn makelparam(lo: i32, hi: i32) -> LPARAM {
        let v = (((hi as u16) as usize) << 16) | ((lo as u16) as usize);
        LPARAM(v as isize)
    }

    fn parse_hwnd(window_id: &str) -> Result<HWND> {
        let raw: isize = window_id
            .trim()
            .parse()
            .map_err(|_| anyhow!("Invalid Win32 HWND: {window_id}"))?;
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        if unsafe { !IsWindow(hwnd).as_bool() } {
            return Err(anyhow!("Window no longer exists: {window_id}"));
        }
        Ok(hwnd)
    }

    fn get_window_text(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 2];
            let got = GetWindowTextW(hwnd, &mut buf);
            if got <= 0 {
                return String::new();
            }
            OsString::from_wide(&buf[..got as usize])
                .to_string_lossy()
                .trim()
                .to_string()
        }
    }

    fn get_class_name(hwnd: HWND) -> String {
        unsafe {
            let mut buf = [0u16; 128];
            let got = GetClassNameW(hwnd, &mut buf);
            if got <= 0 {
                return String::new();
            }
            OsString::from_wide(&buf[..got as usize])
                .to_string_lossy()
                .trim()
                .to_string()
        }
    }

    fn get_process_name(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        unsafe {
            let Ok(h_proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return String::new();
            };
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                h_proc,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(h_proc);
            if !ok || len == 0 {
                return String::new();
            }
            let full = OsString::from_wide(&buf[..len as usize]).to_string_lossy().to_string();
            std::path::Path::new(&full)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or(full)
        }
    }

    fn is_cloaked(hwnd: HWND) -> bool {
        unsafe {
            let mut cloaked: i32 = 0;
            let hr = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            hr.is_ok() && cloaked != 0
        }
    }

    fn ensure_unminimized_silent(hwnd: HWND) {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn resolve_child_target(root_hwnd: HWND, nx: f64, ny: f64) -> (HWND, i32, i32, i32, i32) {
        Self::ensure_unminimized_silent(root_hwnd);
        unsafe {
            let mut rect = RECT::default();
            let _ = GetWindowRect(root_hwnd, &mut rect);
            let w = (rect.right - rect.left).max(1);
            let h = (rect.bottom - rect.top).max(1);
            let sx = (rect.left as f64 + (nx.clamp(0.0, 1000.0) / 1000.0) * (w - 1).max(1) as f64)
                .round() as i32;
            let sy = (rect.top as f64 + (ny.clamp(0.0, 1000.0) / 1000.0) * (h - 1).max(1) as f64)
                .round() as i32;

            let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
            let mut cur = root_hwnd;
            for _ in 0..12 {
                let mut pt = POINT { x: sx, y: sy };
                let _ = ScreenToClient(cur, &mut pt);
                let child = ChildWindowFromPointEx(cur, pt, flags);
                if child.0.is_null() || child == cur {
                    break;
                }
                cur = child;
            }
            let mut final_pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(cur, &mut final_pt);
            (cur, final_pt.x, final_pt.y, sx, sy)
        }
    }

    fn capture_hwnd_rgb(hwnd: HWND) -> Result<RgbImage> {
        Self::ensure_unminimized_silent(hwnd);
        unsafe {
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect)
                .map_err(|e| anyhow!("GetWindowRect failed: {e}"))?;
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 4 || h <= 4 {
                return Err(anyhow!("Window has invalid dimensions: {w}x{h}"));
            }
            let hwnd_dc = GetWindowDC(hwnd);
            if hwnd_dc.is_invalid() {
                return Err(anyhow!("GetWindowDC returned null"));
            }
            let mem_dc = CreateCompatibleDC(hwnd_dc);
            let bmp = CreateCompatibleBitmap(hwnd_dc, w, h);
            let old = SelectObject(mem_dc, bmp);

            let mut ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool();
            if !ok {
                ok = PrintWindow(hwnd, mem_dc, 0).as_bool();
            }
            if !ok {
                ok = BitBlt(mem_dc, 0, 0, w, h, hwnd_dc, 0, 0, SRCCOPY).is_ok();
            }

            let res = if ok {
                Self::dib_to_rgb(mem_dc, bmp, w, h)
            } else {
                Err(anyhow!("PrintWindow and BitBlt failed"))
            };

            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(hwnd, hwnd_dc);
            res
        }
    }

    fn capture_monitor_rgb(&self, monitor: u32) -> Result<(RgbImage, u32, u32)> {
        let monitors = self.list_monitors();
        let target = monitors
            .iter()
            .find(|m| m.index == monitor)
            .or_else(|| monitors.first())
            .cloned()
            .unwrap_or(MonitorGeometry {
                index: 1,
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
                logical_width: 1920.0,
                logical_height: 1080.0,
                scale_x: 1.0,
                scale_y: 1.0,
                ..Default::default()
            });

        let w = target.width.max(1);
        let h = target.height.max(1);
        unsafe {
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err(anyhow!("GetDC(desktop) failed"));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bmp = CreateCompatibleBitmap(screen_dc, w, h);
            let old = SelectObject(mem_dc, bmp);
            let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, target.left, target.top, SRCCOPY).is_ok();
            let img = if ok {
                Self::dib_to_rgb(mem_dc, bmp, w, h)
            } else {
                Err(anyhow!("Desktop BitBlt failed"))
            };
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(HWND::default(), screen_dc);
            Ok((img?, w as u32, h as u32))
        }
    }

    unsafe fn dib_to_rgb(
        mem_dc: HDC,
        bmp: windows::Win32::Graphics::Gdi::HBITMAP,
        w: i32,
        h: i32,
    ) -> Result<RgbImage> {
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if lines == 0 {
            return Err(anyhow!("GetDIBits failed"));
        }
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for px in bgra.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        RgbImage::from_raw(w as u32, h as u32, rgb)
            .ok_or_else(|| anyhow!("Failed to construct RgbImage from DIB"))
    }

    fn vk_for_token(token: &str) -> u16 {
        match token.trim().to_ascii_lowercase().as_str() {
            "backspace" => 0x08,
            "tab" => 0x09,
            "enter" | "return" => 0x0D,
            "shift" => 0x10,
            "ctrl" | "control" => 0x11,
            "alt" | "option" => 0x12,
            "pause" => 0x13,
            "capslock" => 0x14,
            "esc" | "escape" => 0x1B,
            "space" => 0x20,
            "pageup" => 0x21,
            "pagedown" => 0x22,
            "end" => 0x23,
            "home" => 0x24,
            "left" => 0x25,
            "up" => 0x26,
            "right" => 0x27,
            "down" => 0x28,
            "insert" => 0x2D,
            "delete" => 0x2E,
            "win" | "super" | "cmd" | "command" => 0x5B,
            "f1" => 0x70,
            "f2" => 0x71,
            "f3" => 0x72,
            "f4" => 0x73,
            "f5" => 0x74,
            "f6" => 0x75,
            "f7" => 0x76,
            "f8" => 0x77,
            "f9" => 0x78,
            "f10" => 0x79,
            "f11" => 0x7A,
            "f12" => 0x7B,
            s if s.chars().count() == 1 => {
                let ch = s.chars().next().unwrap();
                let scan = unsafe { VkKeyScanW(ch as u16) };
                if scan != -1 {
                    (scan & 0xFF) as u16
                } else {
                    ch.to_ascii_uppercase() as u16
                }
            }
            _ => 0,
        }
    }

    fn send_mouse_abs(x: f64, y: f64, flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS, mouse_data: u32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let dx = (((x - vx as f64) * 65535.0) / (vw - 1).max(1) as f64).round() as i32;
            let dy = (((y - vy as f64) * 65535.0) / (vh - 1).max(1) as f64).round() as i32;
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: mouse_data,
                        dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformBackend for WindowsBackend {
    fn name(&self) -> &'static str {
        "windows_win32"
    }

    fn list_windows(&self) -> Vec<WindowInfo> {
        struct EnumCtx {
            fg: HWND,
            out: Vec<WindowInfo>,
        }

        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || WindowsBackend::is_cloaked(hwnd) {
                return BOOL(1);
            }
            let cls = WindowsBackend::get_class_name(hwnd);
            if matches!(
                cls.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return BOOL(1);
            }
            let title = WindowsBackend::get_window_text(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return BOOL(1);
            }
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            let is_min = IsIconic(hwnd).as_bool();
            if !is_min && (w < 80 || h < 60) {
                return BOOL(1);
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
            ctx.out.push(WindowInfo {
                window_id: (hwnd.0 as isize).to_string(),
                pid,
                app: WindowsBackend::get_process_name(pid),
                title,
                left: rect.left,
                top: rect.top,
                width: w.max(1),
                height: h.max(1),
                is_foreground: !ctx.fg.0.is_null() && hwnd == ctx.fg,
                is_minimized: is_min,
            });
            BOOL(1)
        }

        let mut ctx = EnumCtx {
            fg: unsafe { GetForegroundWindow() },
            out: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM((&mut ctx as *mut EnumCtx) as isize));
        }
        ctx.out
    }

    fn get_window(&self, window_id: &str) -> Option<WindowInfo> {
        let hwnd = Self::parse_hwnd(window_id).ok()?;
        unsafe {
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
            let fg = GetForegroundWindow();
            Some(WindowInfo {
                window_id: (hwnd.0 as isize).to_string(),
                pid,
                app: Self::get_process_name(pid),
                title: Self::get_window_text(hwnd),
                left: rect.left,
                top: rect.top,
                width: (rect.right - rect.left).max(1),
                height: (rect.bottom - rect.top).max(1),
                is_foreground: !fg.0.is_null() && fg == hwnd,
                is_minimized: IsIconic(hwnd).as_bool(),
            })
        }
    }

    fn set_visibility(&self, window_id: &str, watch: bool) -> bool {
        let Ok(hwnd) = Self::parse_hwnd(window_id) else {
            return false;
        };
        unsafe {
            if watch {
                let cmd = if IsIconic(hwnd).as_bool() {
                    SW_RESTORE
                } else {
                    SW_SHOW
                };
                let _ = ShowWindow(hwnd, cmd);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
                let _ = SetForegroundWindow(hwnd);
            } else {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                let _ = SetWindowPos(
                    hwnd,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        true
    }

    fn warm_stream(&self, _window_id: Option<&str>, _monitor: u32) -> bool {
        true
    }

    fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult> {
        let started = Instant::now();
        if let Some(wid) = opts.window_id.as_deref() {
            let hwnd = Self::parse_hwnd(wid)?;
            let img = Self::capture_hwnd_rgb(hwnd)?;
            let lw = img.width();
            let lh = img.height();
            let title = Self::get_window_text(hwnd);
            finalize_rgb_capture(img, opts, lw, lh, title, "win32_printwindow", started)
        } else {
            let (img, lw, lh) = self.capture_monitor_rgb(opts.monitor)?;
            finalize_rgb_capture(
                img,
                opts,
                lw,
                lh,
                format!("Monitor #{}", opts.monitor),
                "win32_bitblt",
                started,
            )
        }
    }

    fn frame_sig(&self, window_id: Option<&str>, monitor: u32) -> Option<ChangeBaseline> {
        let img = if let Some(wid) = window_id {
            let hwnd = Self::parse_hwnd(wid).ok()?;
            Self::capture_hwnd_rgb(hwnd).ok()?
        } else {
            self.capture_monitor_rgb(monitor).ok()?.0
        };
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
                                source: "win32_poll".into(),
                            };
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(16));
        }

        ChangeResult {
            changed: changed_at.is_some(),
            frame_hash: last_hash,
            dom_hash: String::new(),
            diff_pct: last_diff,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            source: "win32_poll".into(),
        }
    }

    fn ax_snapshot(
        &self,
        window_id: &str,
        max_items: usize,
        _include_static_text: bool,
    ) -> SnapshotResult {
        let started = Instant::now();
        let Ok(root_hwnd) = Self::parse_hwnd(window_id) else {
            return SnapshotResult {
                ok: false,
                source: "win32".into(),
                window_id: Some(window_id.to_string()),
                error: Some("Window not found".into()),
                ..Default::default()
            };
        };

        struct ChildCtx {
            root_rect: RECT,
            max_items: usize,
            items: Vec<UiElementInfo>,
        }

        unsafe extern "system" fn cb(chwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut ChildCtx);
            if ctx.items.len() >= ctx.max_items {
                return BOOL(0);
            }
            if !IsWindowVisible(chwnd).as_bool() {
                return BOOL(1);
            }
            let mut crect = RECT::default();
            if GetWindowRect(chwnd, &mut crect).is_err() {
                return BOOL(1);
            }
            let cw = crect.right - crect.left;
            let ch = crect.bottom - crect.top;
            if cw < 12 || ch < 12 {
                return BOOL(1);
            }
            let name = WindowsBackend::get_window_text(chwnd);
            let cls = WindowsBackend::get_class_name(chwnd);
            let cls_low = cls.to_ascii_lowercase();
            if name.is_empty()
                && !matches!(
                    cls_low.as_str(),
                    "edit" | "richedit50w" | "richedit20w" | "chrome_renderwidgethosthwnd"
                )
            {
                return BOOL(1);
            }
            let rw = (ctx.root_rect.right - ctx.root_rect.left).max(1);
            let rh = (ctx.root_rect.bottom - ctx.root_rect.top).max(1);
            let cx = (crect.left + crect.right) as f64 / 2.0;
            let cy = (crect.top + crect.bottom) as f64 / 2.0;
            let nx = (((cx - ctx.root_rect.left as f64) / (rw - 1).max(1) as f64) * 1000.0).round()
                as i32;
            let ny = (((cy - ctx.root_rect.top as f64) / (rh - 1).max(1) as f64) * 1000.0).round()
                as i32;
            if (0..=1000).contains(&nx) && (0..=1000).contains(&ny) {
                let idx = ctx.items.len() + 1;
                ctx.items.push(UiElementInfo {
                    index: idx,
                    ref_id: format!("e{idx}"),
                    role: if cls.is_empty() { "Control".into() } else { cls },
                    name: name.chars().take(60).collect(),
                    value: String::new(),
                    x: nx,
                    y: ny,
                    width: cw,
                    height: ch,
                    actions: vec!["click".into()],
                    focused: false,
                    source: "win32".into(),
                });
            }
            BOOL(1)
        }

        let mut root_rect = RECT::default();
        unsafe {
            let _ = GetWindowRect(root_hwnd, &mut root_rect);
        }
        let mut ctx = ChildCtx {
            root_rect,
            max_items: max_items.max(1),
            items: Vec::new(),
        };
        unsafe {
            let _ = EnumChildWindows(
                root_hwnd,
                Some(cb),
                LPARAM((&mut ctx as *mut ChildCtx) as isize),
            );
        }

        let win = self.get_window(window_id);
        SnapshotResult {
            ok: true,
            source: "win32".into(),
            window_id: Some(window_id.to_string()),
            app: win.as_ref().map(|w| w.app.clone()).unwrap_or_default(),
            title: win.as_ref().map(|w| w.title.clone()).unwrap_or_default(),
            elements: ctx.items,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            ..Default::default()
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
        let started = Instant::now();
        let snap = self.ax_snapshot(window_id, 60, false);
        let q_low = query.map(|s| s.trim().to_ascii_lowercase());
        let r_low = role.map(|s| s.trim().to_ascii_lowercase());
        let ref_clean = ref_str.map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase());

        let matched = snap.elements.into_iter().find(|el| {
            if let Some(rc) = &ref_clean {
                if el.ref_id.to_ascii_lowercase() == *rc {
                    return true;
                }
            }
            if let Some(ql) = &q_low {
                let role_ok = r_low
                    .as_ref()
                    .map(|rl| el.role.to_ascii_lowercase().contains(rl))
                    .unwrap_or(true);
                if role_ok && el.name.to_ascii_lowercase().contains(ql) {
                    return true;
                }
            }
            false
        });

        let Some(el) = matched else {
            return SemanticActResult {
                ok: false,
                mode: "win32".into(),
                action: action.into(),
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                error: Some("Target Win32 control not found".into()),
                ..Default::default()
            };
        };

        let res = match action.to_ascii_lowercase().as_str() {
            "type" | "fill" | "set_value" => self.silent_type(
                window_id,
                text.unwrap_or(""),
                Some(el.x as f64),
                Some(el.y as f64),
                clear_first,
                press_enter,
                allow_stealth,
            ),
            _ => self.silent_click(window_id, el.x as f64, el.y as f64, "left", 1, allow_stealth),
        };

        match res {
            Ok(detail) => SemanticActResult {
                ok: true,
                mode: "win32_postmessage".into(),
                action: action.into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                stealth_used: allow_stealth,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                error: None,
                detail: Some(detail),
            },
            Err(e) => SemanticActResult {
                ok: false,
                mode: "win32_postmessage".into(),
                action: action.into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                error: Some(e.to_string()),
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
        _stealth: bool,
    ) -> Result<Value> {
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, cx, cy, sx, sy) = Self::resolve_child_target(root_hwnd, nx, ny);
        let lp = Self::makelparam(cx, cy);
        let btn = button.trim().to_ascii_lowercase();
        let (down_msg, up_msg, mk) = match btn.as_str() {
            "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON),
            "middle" => (WM_MBUTTONDOWN, WM_MBUTTONUP, MK_MBUTTON),
            _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON),
        };
        unsafe {
            let _ = PostMessageW(root_hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
            let _ = PostMessageW(target_hwnd, WM_SETFOCUS, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(target_hwnd, WM_MOUSEMOVE, WPARAM(0), lp);
            let total = clicks.clamp(1, 3);
            for i in 0..total {
                if i == 1 && btn == "left" {
                    let _ = PostMessageW(target_hwnd, WM_LBUTTONDBLCLK, WPARAM(mk), lp);
                } else {
                    let _ = PostMessageW(target_hwnd, down_msg, WPARAM(mk), lp);
                }
                thread::sleep(Duration::from_millis(10));
                let _ = PostMessageW(target_hwnd, up_msg, WPARAM(0), lp);
                if i + 1 < total {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_win32",
            "window_id": window_id,
            "client_x": cx,
            "client_y": cy,
            "screen_x": sx,
            "screen_y": sy,
        }))
    }

    fn silent_move(&self, window_id: &str, nx: f64, ny: f64) -> Result<Value> {
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, cx, cy, sx, sy) = Self::resolve_child_target(root_hwnd, nx, ny);
        unsafe {
            let _ = PostMessageW(target_hwnd, WM_MOUSEMOVE, WPARAM(0), Self::makelparam(cx, cy));
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_win32",
            "client_x": cx,
            "client_y": cy,
            "screen_x": sx,
            "screen_y": sy,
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
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, _, _, sx, sy) = Self::resolve_child_target(root_hwnd, nx, ny);
        let d = direction.trim().to_ascii_lowercase();
        let mut delta = 120i32 * ticks.abs().clamp(1, 30);
        if d == "down" || d == "left" {
            delta = -delta;
        }
        let wp = WPARAM(((delta as i16 as u16) as usize) << 16);
        let lp = Self::makelparam(sx, sy);
        let msg = if d == "left" || d == "right" {
            WM_MOUSEHWHEEL
        } else {
            WM_MOUSEWHEEL
        };
        unsafe {
            let _ = PostMessageW(target_hwnd, msg, wp, lp);
        }
        Ok(json!({ "ok": true, "mode": "silent_win32", "direction": d, "ticks": ticks }))
    }

    fn silent_drag(
        &self,
        window_id: &str,
        sx: f64,
        sy: f64,
        ex: f64,
        ey: f64,
    ) -> Result<Value> {
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, cx1, cy1, _, _) = Self::resolve_child_target(root_hwnd, sx, sy);
        let (_, cx2, cy2, _, _) = Self::resolve_child_target(root_hwnd, ex, ey);
        unsafe {
            let _ = PostMessageW(target_hwnd, WM_MOUSEMOVE, WPARAM(0), Self::makelparam(cx1, cy1));
            let _ = PostMessageW(
                target_hwnd,
                WM_LBUTTONDOWN,
                WPARAM(MK_LBUTTON),
                Self::makelparam(cx1, cy1),
            );
            for i in 1..=6 {
                let ix = cx1 + ((cx2 - cx1) * i) / 6;
                let iy = cy1 + ((cy2 - cy1) * i) / 6;
                let _ = PostMessageW(
                    target_hwnd,
                    WM_MOUSEMOVE,
                    WPARAM(MK_LBUTTON),
                    Self::makelparam(ix, iy),
                );
                thread::sleep(Duration::from_millis(10));
            }
            let _ = PostMessageW(target_hwnd, WM_LBUTTONUP, WPARAM(0), Self::makelparam(cx2, cy2));
        }
        Ok(json!({ "ok": true, "mode": "silent_win32" }))
    }

    fn silent_key(
        &self,
        window_id: &str,
        keys: &str,
        nx: f64,
        ny: f64,
        _stealth: bool,
    ) -> Result<Value> {
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, _, _, _, _) = Self::resolve_child_target(root_hwnd, nx, ny);
        let parts: Vec<String> = keys
            .replace('-', "+")
            .split('+')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let vks: Vec<u16> = parts
            .iter()
            .map(|p| Self::vk_for_token(p))
            .filter(|&v| v != 0)
            .collect();
        if vks.is_empty() {
            return Err(anyhow!("Unrecognized key combo: {keys}"));
        }
        let is_alt = vks.contains(&0x12);
        let down_msg = if is_alt { WM_SYSKEYDOWN } else { WM_KEYDOWN };
        let up_msg = if is_alt { WM_SYSKEYUP } else { WM_KEYUP };

        unsafe {
            let _ = PostMessageW(root_hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
            let _ = PostMessageW(target_hwnd, WM_SETFOCUS, WPARAM(0), LPARAM(0));
            for &vk in &vks[..vks.len() - 1] {
                let _ = PostMessageW(target_hwnd, down_msg, WPARAM(vk as usize), LPARAM(1));
                thread::sleep(Duration::from_millis(8));
            }
            let last = *vks.last().unwrap();
            let _ = PostMessageW(target_hwnd, down_msg, WPARAM(last as usize), LPARAM(1));
            thread::sleep(Duration::from_millis(10));
            let _ = PostMessageW(
                target_hwnd,
                up_msg,
                WPARAM(last as usize),
                LPARAM(0xC000_0001u32 as isize),
            );
            for &vk in vks[..vks.len() - 1].iter().rev() {
                let _ = PostMessageW(
                    target_hwnd,
                    up_msg,
                    WPARAM(vk as usize),
                    LPARAM(0xC000_0001u32 as isize),
                );
            }
        }
        Ok(json!({ "ok": true, "mode": "silent_win32", "keys": parts.join("+") }))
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
        let tx = nx.unwrap_or(500.0);
        let ty = ny.unwrap_or(500.0);
        if nx.is_some() && ny.is_some() {
            self.silent_click(window_id, tx, ty, "left", 1, stealth)?;
            thread::sleep(Duration::from_millis(20));
        }
        let root_hwnd = Self::parse_hwnd(window_id)?;
        let (target_hwnd, _, _, _, _) = Self::resolve_child_target(root_hwnd, tx, ty);
        unsafe {
            let _ = PostMessageW(root_hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
            let _ = PostMessageW(target_hwnd, WM_SETFOCUS, WPARAM(0), LPARAM(0));
        }
        if clear_first {
            let _ = self.silent_key(window_id, "ctrl+a", tx, ty, stealth);
            let _ = self.silent_key(window_id, "backspace", tx, ty, stealth);
        }
        unsafe {
            for unit in text.encode_utf16() {
                let _ = PostMessageW(target_hwnd, WM_CHAR, WPARAM(unit as usize), LPARAM(1));
            }
        }
        if press_enter {
            let _ = self.silent_key(window_id, "enter", tx, ty, stealth);
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_win32_wm_char",
            "typed_length": text.chars().count(),
        }))
    }

    fn list_monitors(&self) -> Vec<MonitorGeometry> {
        unsafe extern "system" fn cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            let out = &mut *(lparam.0 as *mut Vec<MonitorGeometry>);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut info).as_bool() {
                let r = info.rcMonitor;
                let w = (r.right - r.left).max(1);
                let h = (r.bottom - r.top).max(1);
                out.push(MonitorGeometry {
                    index: (out.len() + 1) as u32,
                    left: r.left,
                    top: r.top,
                    width: w,
                    height: h,
                    logical_left: r.left as f64,
                    logical_top: r.top as f64,
                    logical_width: w as f64,
                    logical_height: h as f64,
                    scale_x: 1.0,
                    scale_y: 1.0,
                });
            }
            BOOL(1)
        }
        let mut out = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(cb),
                LPARAM((&mut out as *mut Vec<MonitorGeometry>) as isize),
            );
        }
        out
    }

    fn cursor_pos(&self) -> (i32, i32) {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        (pt.x, pt.y)
    }

    fn fg_click(&self, x: f64, y: f64, button: &str, clicks: u32) -> Result<Value> {
        let (down, up) = match button.trim().to_ascii_lowercase().as_str() {
            "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        };
        Self::send_mouse_abs(x, y, MOUSEEVENTF_MOVE, 0);
        for _ in 0..clicks.clamp(1, 3) {
            Self::send_mouse_abs(x, y, down, 0);
            thread::sleep(Duration::from_millis(12));
            Self::send_mouse_abs(x, y, up, 0);
            thread::sleep(Duration::from_millis(15));
        }
        Ok(json!({ "ok": true, "mode": "fg_win32", "x": x, "y": y }))
    }

    fn fg_move(&self, x: f64, y: f64) -> Result<Value> {
        Self::send_mouse_abs(x, y, MOUSEEVENTF_MOVE, 0);
        Ok(json!({ "ok": true, "mode": "fg_win32", "x": x, "y": y }))
    }

    fn fg_scroll(&self, x: f64, y: f64, direction: &str, ticks: i32) -> Result<Value> {
        Self::send_mouse_abs(x, y, MOUSEEVENTF_MOVE, 0);
        let d = direction.trim().to_ascii_lowercase();
        let mut delta = 120i32 * ticks.abs().clamp(1, 30);
        if d == "down" || d == "left" {
            delta = -delta;
        }
        let flag = if d == "left" || d == "right" {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        };
        Self::send_mouse_abs(x, y, flag, delta as u32);
        Ok(json!({ "ok": true, "mode": "fg_win32", "direction": d, "ticks": ticks }))
    }

    fn fg_drag(&self, sx: f64, sy: f64, ex: f64, ey: f64) -> Result<Value> {
        Self::send_mouse_abs(sx, sy, MOUSEEVENTF_MOVE, 0);
        Self::send_mouse_abs(sx, sy, MOUSEEVENTF_LEFTDOWN, 0);
        for i in 1..=8 {
            let t = i as f64 / 8.0;
            Self::send_mouse_abs(sx + (ex - sx) * t, sy + (ey - sy) * t, MOUSEEVENTF_MOVE, 0);
            thread::sleep(Duration::from_millis(10));
        }
        Self::send_mouse_abs(ex, ey, MOUSEEVENTF_LEFTUP, 0);
        Ok(json!({ "ok": true, "mode": "fg_win32" }))
    }

    fn fg_key(&self, keys: &str) -> Result<Value> {
        let parts: Vec<String> = keys
            .replace('-', "+")
            .split('+')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let vks: Vec<u16> = parts
            .iter()
            .map(|p| Self::vk_for_token(p))
            .filter(|&v| v != 0)
            .collect();
        if vks.is_empty() {
            return Err(anyhow!("Unrecognized key combo: {keys}"));
        }
        let mut inputs = Vec::with_capacity(vks.len() * 2);
        for &vk in &vks {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        ..Default::default()
                    },
                },
            });
        }
        for &vk in vks.iter().rev() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        dwFlags: KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            });
        }
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
        Ok(json!({ "ok": true, "mode": "fg_win32", "keys": parts.join("+") }))
    }

    fn fg_type(&self, text: &str, clear_first: bool, press_enter: bool) -> Result<Value> {
        if clear_first {
            let _ = self.fg_key("ctrl+a");
            let _ = self.fg_key("backspace");
        }
        let mut inputs = Vec::new();
        for unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        ..Default::default()
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            });
        }
        if !inputs.is_empty() {
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
        if press_enter {
            let _ = self.fg_key("enter");
        }
        Ok(json!({
            "ok": true,
            "mode": "fg_win32",
            "typed_length": text.chars().count(),
        }))
    }

    fn check_global_stop_hotkey(&self) -> bool {
        unsafe {
            let ctrl = (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
            let alt = (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
            let q = (GetAsyncKeyState(0x51) as u16 & 0x8000) != 0;
            ctrl && alt && q
        }
    }

    fn permissions_status(&self) -> Value {
        json!({
            "platform": "windows",
            "backend": self.name(),
            "sc_access": true,
            "ax_access": true,
        })
    }

    fn run_hud_daemon(&self, _port: u16, _demo: bool) -> i32 {
        0
    }
}
