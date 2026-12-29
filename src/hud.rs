//! Native MacBook Dynamic Island, Latency Telemetry & Guide Annotation Bridge (v5.0 Pure Rust).
//!
//! - Non-blocking localhost UDP client (`127.0.0.1:47866`, `AGY_HUD_PORT`, `AGY_DISABLE_HUD=1`).
//! - Self-spawns the current binary (`std::env::current_exe()`) with `["hud"]` (detached via `setsid`)
//!   if `/tmp/agy_hud_<uid>.pid` is not alive — zero external `agy-hud` binary needed.
//! - Fast mtime-cached state reader for `/tmp/agy_hud_state_<uid>.json` (`stop_ts`, `auth_resolved_ts`,
//!   `watching`, `auth_active`) plus an in-process `AtomicBool` emergency stop latch (<1ms abort).

use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::types::{now_unix_secs, AnnotationItem, HudTargetMeta};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HudDiskState {
    #[serde(default)]
    pub watching: Option<bool>,
    #[serde(default)]
    pub stop_ts: f64,
    #[serde(default)]
    pub auth_resolved_ts: f64,
    #[serde(default)]
    pub auth_active: bool,
    #[serde(default)]
    pub updated_ts: f64,
    #[serde(default)]
    pub pid: i32,
}

#[derive(Debug)]
struct StateCache {
    reset_ts: f64,
    cached_mtime: Option<SystemTime>,
    cached_state: HudDiskState,
}

pub struct HudBridge {
    port: u16,
    enabled: bool,
    auto_spawn: bool,
    state_file: PathBuf,
    pid_file: PathBuf,
    sock: Mutex<Option<UdpSocket>>,
    last_spawn_attempt: Mutex<f64>,
    state_cache: Mutex<StateCache>,
    stop_latch: AtomicBool,
}

impl Default for HudBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HudBridge {
    pub fn new() -> Self {
        let port = std::env::var("AGY_HUD_PORT")
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(47866);
        let disabled = std::env::var("AGY_DISABLE_HUD")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        let enabled = cfg!(target_os = "macos") && !disabled;

        let uid = current_uid();
        let state_file = PathBuf::from(format!("/tmp/agy_hud_state_{uid}.json"));
        let pid_file = PathBuf::from(format!("/tmp/agy_hud_{uid}.pid"));

        Self {
            port,
            enabled,
            auto_spawn: true,
            state_file,
            pid_file,
            sock: Mutex::new(None),
            last_spawn_attempt: Mutex::new(0.0),
            state_cache: Mutex::new(StateCache {
                reset_ts: now_unix_secs(),
                cached_mtime: None,
                cached_state: HudDiskState::default(),
            }),
            stop_latch: AtomicBool::new(false),
        }
    }

    /// Custom constructor useful for testing with isolated ports and temp files.
    pub fn with_config(
        port: u16,
        enabled: bool,
        auto_spawn: bool,
        state_file: PathBuf,
        pid_file: PathBuf,
    ) -> Self {
        Self {
            port,
            enabled,
            auto_spawn,
            state_file,
            pid_file,
            sock: Mutex::new(None),
            last_spawn_attempt: Mutex::new(0.0),
            state_cache: Mutex::new(StateCache {
                reset_ts: now_unix_secs(),
                cached_mtime: None,
                cached_state: HudDiskState::default(),
            }),
            stop_latch: AtomicBool::new(false),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_daemon_alive(&self) -> bool {
        let Ok(raw) = fs::read_to_string(&self.pid_file) else {
            return false;
        };
        let Ok(pid) = raw.trim().parse::<i32>() else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        process_alive(pid)
    }

    /// Ensure the self-contained `agy-computer-use hud` daemon is running.
    pub fn ensure_running(&self) -> bool {
        if !self.enabled {
            return false;
        }
        if !self.auto_spawn {
            return true;
        }
        if self.is_daemon_alive() {
            return true;
        }
        let now = now_unix_secs();
        {
            let Ok(mut last) = self.last_spawn_attempt.lock() else {
                return false;
            };
            if now - *last < 2.0 {
                return false;
            }
            *last = now;
        }

        let Some(exe) = resolve_hud_executable() else {
            return false;
        };

        let mut cmd = Command::new(exe);
        cmd.arg("hud")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if self.port != 47866 {
            cmd.env("AGY_HUD_PORT", self.port.to_string());
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Safety: `setsid()` is async-signal-safe per POSIX.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }

        if cmd.spawn().is_err() {
            return false;
        }

        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(20));
            if self.is_daemon_alive() {
                return true;
            }
        }
        true
    }

    fn send_payload(&self, payload: &Value) {
        if !self.enabled {
            return;
        }
        if !self.ensure_running() {
            return;
        }
        let Ok(raw) = serde_json::to_vec(payload) else {
            return;
        };
        let Ok(mut guard) = self.sock.lock() else {
            return;
        };
        if guard.is_none() {
            if let Ok(s) = UdpSocket::bind("127.0.0.1:0") {
                let _ = s.set_nonblocking(true);
                *guard = Some(s);
            }
        }
        if let Some(ref sock) = *guard {
            let addr: SocketAddr = ([127, 0, 0, 1], self.port).into();
            let _ = sock.send_to(&raw, addr);
        }
    }

    pub fn read_state(&self, force: bool) -> HudDiskState {
        if !self.enabled {
            return HudDiskState::default();
        }
        let Ok(mut cache) = self.state_cache.lock() else {
            return HudDiskState::default();
        };
        let mtime = fs::metadata(&self.state_file)
            .ok()
            .and_then(|m| m.modified().ok());
        if let Some(mt) = mtime {
            if force || cache.cached_mtime != Some(mt) {
                if let Ok(text) = fs::read_to_string(&self.state_file) {
                    if let Ok(parsed) = serde_json::from_str::<HudDiskState>(&text) {
                        cache.cached_mtime = Some(mt);
                        cache.cached_state = parsed;
                    }
                }
            }
        }
        cache.cached_state.clone()
    }

    /// Trip the in-process atomic emergency stop latch immediately (<1ms).
    pub fn trigger_stop(&self) {
        self.stop_latch.store(true, Ordering::SeqCst);
    }

    /// Check only the in-process atomic emergency stop latch (<10ns).
    pub fn is_stop_latched(&self) -> bool {
        self.stop_latch.load(Ordering::Acquire)
    }

    /// Check whether an emergency stop was triggered in-process OR via HUD Stop / Double-Esc.
    pub fn check_stop_clicked(&self) -> bool {
        if self.stop_latch.load(Ordering::Acquire) {
            return true;
        }
        if !self.enabled {
            return false;
        }
        let Ok(mut cache) = self.state_cache.lock() else {
            return false;
        };
        if let Some(mt) = fs::metadata(&self.state_file)
            .ok()
            .and_then(|m| m.modified().ok())
        {
            if cache.cached_mtime != Some(mt) {
                if let Ok(text) = fs::read_to_string(&self.state_file) {
                    if let Ok(parsed) = serde_json::from_str::<HudDiskState>(&text) {
                        cache.cached_mtime = Some(mt);
                        cache.cached_state = parsed;
                    }
                }
            }
        }
        let stop_ts = cache.cached_state.stop_ts;
        if stop_ts > cache.reset_ts {
            cache.reset_ts = stop_ts + 0.001;
            self.stop_latch.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// Reset both the in-process emergency stop latch and the disk stop watermark.
    pub fn clear_stop(&self) {
        self.stop_latch.store(false, Ordering::SeqCst);
        if let Ok(mut cache) = self.state_cache.lock() {
            let now = now_unix_secs();
            cache.reset_ts = now.max(cache.cached_state.stop_ts + 0.001);
        }
    }

    /// Returns `true` if the user clicked "我已完成" in the Dynamic Island since `since_ts`.
    pub fn check_auth_resolved(&self, since_ts: f64) -> bool {
        if !self.enabled {
            return false;
        }
        let st = self.read_state(true);
        st.auth_resolved_ts > since_ts
    }

    pub fn is_auth_active(&self) -> bool {
        if !self.enabled {
            return false;
        }
        self.read_state(false).auth_active
    }

    pub fn is_watching(&self, fallback: bool) -> bool {
        if !self.enabled {
            return fallback;
        }
        self.read_state(false).watching.unwrap_or(fallback)
    }

    fn attach_target_meta(
        msg: &mut Map<String, Value>,
        meta: Option<&HudTargetMeta>,
        latency_ms: Option<f64>,
        parallel_lanes: usize,
    ) {
        if let Some(m) = meta {
            if m.pid > 0 {
                msg.insert("pid".into(), json!(m.pid));
            }
            if m.window_id_int > 0 {
                msg.insert("window_id".into(), json!(m.window_id_int));
            }
            if !m.app.is_empty() {
                msg.insert("app".into(), json!(m.app));
            }
            if let Some(b) = m.bounds {
                msg.insert("bounds".into(), json!([b[0], b[1], b[2], b[3]]));
            }
            if m.inset_top >= 0.0 {
                msg.insert("inset_top".into(), json!(m.inset_top));
            }
            if let Some(cs) = m.content_size {
                msg.insert("content_size".into(), json!([cs[0], cs[1]]));
            }
        }
        if let Some(ms) = latency_ms {
            if ms > 0.0 && ms.is_finite() {
                msg.insert("latency_ms".into(), json!((ms * 10.0).round() / 10.0));
            }
        }
        if parallel_lanes > 1 {
            msg.insert("parallel_lanes".into(), json!(parallel_lanes));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn notify_status(
        &self,
        text: &str,
        phase: &str,
        meta: Option<&HudTargetMeta>,
        done: bool,
        auto_hide_sec: Option<f64>,
        latency_ms: Option<f64>,
        parallel_lanes: usize,
    ) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("status"));
        msg.insert("text".into(), json!(text));
        msg.insert("phase".into(), json!(if done { "done" } else { phase }));
        msg.insert("done".into(), json!(done));
        let hide = auto_hide_sec.unwrap_or(if done { 1.6 } else { 4.2 });
        msg.insert("auto_hide_sec".into(), json!(hide));
        Self::attach_target_meta(&mut msg, meta, latency_ms, parallel_lanes);
        self.send_payload(&Value::Object(msg));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn notify_cursor(
        &self,
        nx: f64,
        ny: f64,
        kind: &str,
        badge: &str,
        text: &str,
        phase: &str,
        meta: Option<&HudTargetMeta>,
        latency_ms: Option<f64>,
        parallel_lanes: usize,
    ) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("cursor"));
        msg.insert("nx".into(), json!(nx));
        msg.insert("ny".into(), json!(ny));
        msg.insert("kind".into(), json!(kind));
        msg.insert("badge".into(), json!(badge));
        msg.insert("phase".into(), json!(phase));
        msg.insert("auto_hide_sec".into(), json!(4.2));
        if !text.is_empty() {
            msg.insert("text".into(), json!(text));
        }
        Self::attach_target_meta(&mut msg, meta, latency_ms, parallel_lanes);
        self.send_payload(&Value::Object(msg));
    }

    pub fn notify_watch(&self, watching: bool, text: &str, meta: Option<&HudTargetMeta>) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("watch"));
        msg.insert("watching".into(), json!(watching));
        if !text.is_empty() {
            msg.insert("text".into(), json!(text));
        }
        Self::attach_target_meta(&mut msg, meta, None, 0);
        self.send_payload(&Value::Object(msg));
    }

    pub fn notify_annotate(
        &self,
        items: &[AnnotationItem],
        duration_sec: f64,
        text: &str,
        meta: Option<&HudTargetMeta>,
    ) {
        let raw_items: Vec<Value> = items
            .iter()
            .take(12)
            .enumerate()
            .map(|(idx, it)| {
                let id = it.step.unwrap_or((idx + 1) as u32);
                let is_box = it.x2 > it.x1 && it.y2 > it.y1;
                let (x, y, w, h, default_kind) = if is_box {
                    (
                        (it.x1 + it.x2) * 0.5,
                        (it.y1 + it.y2) * 0.5,
                        it.x2 - it.x1,
                        it.y2 - it.y1,
                        "box",
                    )
                } else {
                    (it.x1, it.y1, 0.0, 0.0, "ring")
                };
                let label = if it.label.is_empty() {
                    format!("#{id}")
                } else {
                    it.label.chars().take(36).collect()
                };
                let color = it.color.as_deref().unwrap_or("cyan");
                let kind = it.style.as_deref().unwrap_or(default_kind);
                json!({
                    "id": id,
                    "x": x,
                    "y": y,
                    "w": w,
                    "h": h,
                    "x1": it.x1,
                    "y1": it.y1,
                    "x2": it.x2,
                    "y2": it.y2,
                    "label": label,
                    "color": color,
                    "kind": kind,
                })
            })
            .collect();
        self.notify_annotate_raw(&raw_items, duration_sec, text, meta);
    }

    pub fn notify_annotate_raw(
        &self,
        items: &[Value],
        duration_sec: f64,
        text: &str,
        meta: Option<&HudTargetMeta>,
    ) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("annotate"));
        msg.insert("items".into(), json!(items.iter().take(12).collect::<Vec<_>>()));
        msg.insert("duration_sec".into(), json!(duration_sec.clamp(1.0, 30.0)));
        msg.insert(
            "text".into(),
            json!(if text.is_empty() {
                "屏幕指引标注"
            } else {
                text
            }),
        );
        msg.insert("phase".into(), json!("guide"));
        Self::attach_target_meta(&mut msg, meta, None, 0);
        self.send_payload(&Value::Object(msg));
    }

    pub fn notify_clear_annotations(&self) {
        self.send_payload(&json!({ "cmd": "clear_annotations" }));
    }

    pub fn notify_auth(
        &self,
        title: &str,
        text: &str,
        pop_window: bool,
        meta: Option<&HudTargetMeta>,
    ) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("auth"));
        msg.insert("title".into(), json!(title));
        msg.insert("text".into(), json!(text));
        msg.insert("pop_window".into(), json!(pop_window));
        msg.insert("phase".into(), json!("auth"));
        Self::attach_target_meta(&mut msg, meta, None, 0);
        self.send_payload(&Value::Object(msg));
    }

    pub fn notify_auth_done(&self, text: &str, meta: Option<&HudTargetMeta>) {
        let mut msg = Map::new();
        msg.insert("cmd".into(), json!("auth_done"));
        msg.insert(
            "text".into(),
            json!(if text.is_empty() {
                "✓ 登录授权已完成 · 已切回后台继续执行"
            } else {
                text
            }),
        );
        msg.insert("phase".into(), json!("work"));
        Self::attach_target_meta(&mut msg, meta, None, 0);
        self.send_payload(&Value::Object(msg));
    }

    pub fn notify_permission(&self, title: &str, text: &str, pref_url: &str) {
        let eff_title = if title.is_empty() {
            "需要开启 macOS 屏幕录制 / 辅助功能权限"
        } else {
            title
        };
        let eff_text = if text.is_empty() {
            "点击下方按钮打开系统设置勾选 Antigravity，完成后点「已开启」"
        } else {
            text
        };
        let eff_url = if pref_url.is_empty() {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        } else {
            pref_url
        };
        self.send_payload(&json!({
            "cmd": "permission",
            "title": eff_title,
            "text": eff_text,
            "pref_url": eff_url,
            "phase": "auth",
        }));
    }
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getuid() as u32 }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn process_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn resolve_hud_executable() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            let bundled = home
                .join(".gemini")
                .join("agy-computer-use")
                .join("AGYComputerUse.app")
                .join("Contents")
                .join("MacOS")
                .join("agy-computer-use");
            if bundled.is_file() {
                return Some(bundled);
            }
        }
    }
    let exe = std::env::current_exe().ok()?;
    // Guard against re-executing a `cargo test` harness inside target/.../deps/.
    let in_deps = exe
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("deps");
    if in_deps {
        let sibling = exe.parent()?.parent()?.join("agy-computer-use");
        if sibling.is_file() {
            return Some(sibling);
        }
        return None;
    }
    Some(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_notifications_and_state_file_roundtrip() {
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("bind receiver");
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();

        let tmp = std::env::temp_dir();
        let unique = std::process::id();
        let state_file = tmp.join(format!("agy_hud_test_state_{unique}_{port}.json"));
        let pid_file = tmp.join(format!("agy_hud_test_pid_{unique}_{port}.pid"));
        let _ = fs::remove_file(&state_file);
        let _ = fs::remove_file(&pid_file);

        let hud = HudBridge::with_config(port, true, false, state_file.clone(), pid_file.clone());

        let meta = HudTargetMeta {
            pid: 1234,
            window_id_int: 99,
            app: "Chrome".into(),
            bounds: Some([10.0, 20.0, 800.0, 600.0]),
            inset_top: 40.0,
            content_size: Some([800.0, 560.0]),
        };

        hud.notify_status("测试状态", "work", Some(&meta), false, None, Some(4.26), 10);
        let mut buf = [0u8; 4096];
        let (n, _) = receiver.recv_from(&mut buf).expect("recv status");
        let v: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(v["cmd"], "status");
        assert_eq!(v["text"], "测试状态");
        assert_eq!(v["latency_ms"], 4.3);
        assert_eq!(v["parallel_lanes"], 10);
        assert_eq!(v["app"], "Chrome");

        hud.notify_cursor(500.0, 300.0, "click", "AI", "点按钮", "click", Some(&meta), Some(3.1), 0);
        let (n, _) = receiver.recv_from(&mut buf).expect("recv cursor");
        let v: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(v["cmd"], "cursor");
        assert_eq!(v["nx"], 500.0);
        assert_eq!(v["ny"], 300.0);

        hud.notify_annotate(
            &[AnnotationItem {
                x1: 100.0,
                y1: 200.0,
                x2: 300.0,
                y2: 260.0,
                label: "点这里".into(),
                step: Some(1),
                color: Some("amber".into()),
                style: None,
            }],
            5.0,
            "指引",
            Some(&meta),
        );
        let (n, _) = receiver.recv_from(&mut buf).expect("recv annotate");
        let v: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(v["cmd"], "annotate");
        assert_eq!(v["items"][0]["x"], 200.0);
        assert_eq!(v["items"][0]["y"], 230.0);
        assert_eq!(v["items"][0]["w"], 200.0);
        assert_eq!(v["items"][0]["h"], 60.0);
        assert_eq!(v["items"][0]["kind"], "box");

        hud.notify_clear_annotations();
        let (n, _) = receiver.recv_from(&mut buf).expect("recv clear");
        let v: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(v["cmd"], "clear_annotations");

        // Test disk state + stop latch + auth resolved
        assert!(!hud.check_stop_clicked());
        let future_ts = now_unix_secs() + 10.0;
        fs::write(
            &state_file,
            json!({
                "watching": true,
                "stop_ts": future_ts,
                "auth_resolved_ts": future_ts,
                "auth_active": true,
            })
            .to_string(),
        )
        .unwrap();

        assert!(hud.is_watching(false));
        assert!(hud.is_auth_active());
        assert!(hud.check_auth_resolved(future_ts - 1.0));
        assert!(hud.check_stop_clicked());
        assert!(hud.is_stop_latched());

        hud.clear_stop();
        assert!(!hud.is_stop_latched());
        assert!(!hud.check_stop_clicked());

        // Atomic in-process latch works in <1ms without touching disk
        hud.trigger_stop();
        assert!(hud.check_stop_clicked());
        hud.clear_stop();
        assert!(!hud.check_stop_clicked());

        let _ = fs::remove_file(&state_file);
        let _ = fs::remove_file(&pid_file);
    }
}
