//! Pure Rust 10-Way Parallel Core Desktop & Silent-Window Computer Use Engine (v5.0).
//!
//! Architecture:
//! - Per-session `tokio::sync::Mutex<SessionInner>` inside `RwLock<HashMap<String, Arc<WindowSession>>>`
//!   -> ZERO global execution lock -> true 10-way concurrent multi-window / multi-tab control across cores.
//! - Every synchronous `PlatformBackend` FFI/OS call runs inside `tokio::task::spawn_blocking` so
//!   Tokio worker threads never stall.
//! - True 10-way parallel CDP browser lanes: shares one silent Chromium/Edge process via
//!   `CdpSession::create_target` (<60ms/lane) OR isolated `--user-data-dir` per account.
//! - Sub-6ms GPU capture (macOS ScreenCaptureKit / CDP raw zero-reencode JPEG) + ROI `crop` +
//!   `if_changed` unchanged skip + zero-blind-sleep `smart_settle`.
//! - FlashCUA compact RIL micro-DSL (`run_script`), `execute_batch`, `execute_parallel` (`JoinSet`),
//!   <1ms atomic emergency stop, and optional `confirm_destructive` high-risk guardrail.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinSet;

use crate::cdp::{allocate_free_port, find_browser_binary, find_cdp_browser_pid, CdpSession};
use crate::hud::HudBridge;
use crate::platform::{finalize_rgb_capture, PlatformBackend};
use crate::ril::{parse_ril_script, RilAction};
use crate::types::{
    now_unix_secs, AuthGate, CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult,
    HudTargetMeta, MonitorGeometry, UiElementInfo, WindowInfo,
};

pub type ConfirmHook = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Raised when emergency stop, Double-Esc, Ctrl+Alt+Q, or HUD Stop is triggered.
#[derive(Debug, Clone)]
pub struct EmergencyStopError(pub String);

impl fmt::Display for EmergencyStopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EmergencyStopError {}

/// Convenience helper for callers (e.g. MCP server) to downcast `EmergencyStopError`.
pub fn is_emergency_stop(err: &anyhow::Error) -> bool {
    err.downcast_ref::<EmergencyStopError>().is_some()
}

#[derive(Debug, Clone)]
struct SessionInner {
    session_id: String,
    execution_mode: String,
    bound_window_id: Option<String>,
    watching_window: bool,
    virtual_cursor_norm: (i32, i32),
    last_marker: Option<(i32, i32, String, f64)>,
    last_frame_hash: String,
    cached_elements: Vec<UiElementInfo>,
    last_used_ts: f64,
}

impl SessionInner {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            execution_mode: "silent_window".to_string(),
            bound_window_id: None,
            watching_window: false,
            virtual_cursor_norm: (500, 500),
            last_marker: None,
            last_frame_hash: String::new(),
            cached_elements: Vec::new(),
            last_used_ts: now_unix_secs(),
        }
    }

    fn fresh_marker(&self) -> Option<(i32, i32)> {
        self.last_marker.as_ref().and_then(|(x, y, _, ts)| {
            if now_unix_secs() - *ts < 8.0 {
                Some((*x, *y))
            } else {
                None
            }
        })
    }

    fn to_state_json(&self, win: Option<&WindowInfo>, active_sessions_count: usize) -> Value {
        json!({
            "session_id": self.session_id,
            "execution_mode": self.execution_mode,
            "bound_window_id": self.bound_window_id,
            "bound_window": win.map(|w| w.to_display_json()),
            "watching_window": self.watching_window,
            "virtual_cursor": {
                "x": self.virtual_cursor_norm.0,
                "y": self.virtual_cursor_norm.1,
            },
            "active_sessions_count": active_sessions_count,
        })
    }
}

/// Isolated execution lane with its own async mutex (zero global execution lock).
pub struct WindowSession {
    pub session_id: String,
    inner: AsyncMutex<SessionInner>,
}

impl WindowSession {
    fn new(session_id: String) -> Self {
        Self {
            inner: AsyncMutex::new(SessionInner::new(session_id.clone())),
            session_id,
        }
    }
}

/// Async 10-way parallel cross-platform Computer Use execution engine v5.0.
pub struct DesktopEngine {
    platform: Arc<dyn PlatformBackend>,
    hud: Arc<HudBridge>,
    sessions: StdRwLock<HashMap<String, Arc<WindowSession>>>,
    cdp_sessions: StdRwLock<HashMap<String, Arc<CdpSession>>>,
    cdp_pids: StdRwLock<HashMap<String, u32>>,
    cdp_port: StdRwLock<Option<u16>>,
    cdp_host_wid: StdRwLock<Option<String>>,
    cdp_browser_pid: AtomicU32,
    cdp_launch_lock: AsyncMutex<()>,
    hud_meta_cache: StdRwLock<HashMap<String, (f64, HudTargetMeta)>>,
    fg_lock: AsyncMutex<()>,
    stop_flag: AtomicBool,
    hud_stop_until: StdMutex<f64>,
    active_parallel_lanes: AtomicUsize,
    confirm_destructive: AtomicBool,
    confirm_hook: StdRwLock<Option<ConfirmHook>>,
    history: StdMutex<VecDeque<Value>>,
    max_image_dim: u32,
    jpeg_quality: u8,
}

impl DesktopEngine {
    pub fn new(platform: Arc<dyn PlatformBackend>) -> Self {
        Self::with_config(platform, Arc::new(HudBridge::new()), 1280, 74)
    }

    pub fn with_config(
        platform: Arc<dyn PlatformBackend>,
        hud: Arc<HudBridge>,
        max_image_dim: u32,
        jpeg_quality: u8,
    ) -> Self {
        let mut sessions = HashMap::new();
        sessions.insert(
            "default".to_string(),
            Arc::new(WindowSession::new("default".to_string())),
        );
        let confirm_default = std::env::var("AGY_CONFIRM_DESTRUCTIVE")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        Self {
            platform,
            hud,
            sessions: StdRwLock::new(sessions),
            cdp_sessions: StdRwLock::new(HashMap::new()),
            cdp_pids: StdRwLock::new(HashMap::new()),
            cdp_port: StdRwLock::new(None),
            cdp_host_wid: StdRwLock::new(None),
            cdp_browser_pid: AtomicU32::new(0),
            cdp_launch_lock: AsyncMutex::new(()),
            hud_meta_cache: StdRwLock::new(HashMap::new()),
            fg_lock: AsyncMutex::new(()),
            stop_flag: AtomicBool::new(false),
            hud_stop_until: StdMutex::new(0.0),
            active_parallel_lanes: AtomicUsize::new(0),
            confirm_destructive: AtomicBool::new(confirm_default),
            confirm_hook: StdRwLock::new(None),
            history: StdMutex::new(VecDeque::with_capacity(120)),
            max_image_dim: max_image_dim.max(256),
            jpeg_quality: jpeg_quality.clamp(20, 95),
        }
    }

    pub fn platform(&self) -> &Arc<dyn PlatformBackend> {
        &self.platform
    }

    pub fn hud(&self) -> &Arc<HudBridge> {
        &self.hud
    }

    pub fn set_confirm_destructive(&self, enabled: bool) {
        self.confirm_destructive.store(enabled, Ordering::SeqCst);
    }

    pub fn confirm_destructive(&self) -> bool {
        self.confirm_destructive.load(Ordering::Acquire)
    }

    pub fn set_confirm_hook(&self, hook: Option<ConfirmHook>) {
        if let Ok(mut guard) = self.confirm_hook.write() {
            *guard = hook;
        }
    }

    /// Detect high-risk / destructive UI actions (used when `confirm_destructive` is enabled).
    pub fn is_high_risk_action(action: &str, detail: &str) -> bool {
        let act = action.trim().to_ascii_lowercase();
        let det = detail.trim().to_lowercase();
        if act == "key" {
            let norm = det.replace('-', "+");
            if matches!(
                norm.as_str(),
                "cmd+q"
                    | "command+q"
                    | "alt+f4"
                    | "cmd+backspace"
                    | "command+backspace"
                    | "cmd+shift+backspace"
                    | "ctrl+alt+del"
                    | "ctrl+alt+delete"
            ) {
                return true;
            }
        }
        const HIGH_RISK_KEYWORDS: &[&str] = &[
            "删除",
            "清空",
            "彻底删除",
            "格式化",
            "注销",
            "支付",
            "立即付款",
            "确认付款",
            "转账",
            "提交订单",
            "rm -rf",
            "drop table",
            "delete account",
            "erase all",
            "factory reset",
            "format disk",
            "confirm payment",
            "place order",
        ];
        HIGH_RISK_KEYWORDS.iter().any(|kw| det.contains(kw))
    }

    /// Guardrail check invoked before potentially destructive actions when `confirm_destructive` is on.
    pub fn check_high_risk_action(&self, action: &str, detail: &str) -> Result<()> {
        if !self.confirm_destructive.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !Self::is_high_risk_action(action, detail) {
            return Ok(());
        }
        if let Ok(guard) = self.confirm_hook.read() {
            if let Some(ref hook) = *guard {
                if hook(action, detail) {
                    return Ok(());
                }
                return Err(anyhow!(
                    "高危操作「{action}: {detail}」未获本地确认，已拦截。"
                ));
            }
        }
        self.hud.notify_status(
            &format!("⚠️ 已拦截高危操作: {action}"),
            "auth",
            None,
            false,
            Some(4.0),
            None,
            0,
        );
        Err(anyhow!(
            "安全模式（confirm_destructive）已拦截高危操作「{action}: {detail}」，请向用户确认后再执行。"
        ))
    }

    // ------------------------------------------------------------------
    // Emergency Stop (<1ms Atomic Latch + HUD Stop / Double-Esc / Hotkey)
    // ------------------------------------------------------------------
    pub fn trigger_emergency_stop(&self, reason: &str) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.hud.trigger_stop();
        self.record_history("emergency_stop", json!({ "reason": reason }));
    }

    pub fn reset_emergency_stop(&self) {
        self.stop_flag.store(false, Ordering::SeqCst);
        if let Ok(mut until) = self.hud_stop_until.lock() {
            *until = 0.0;
        }
        self.hud.clear_stop();
    }

    pub fn is_stopped(&self) -> bool {
        if self.stop_flag.load(Ordering::Acquire) || self.hud.is_stop_latched() {
            return true;
        }
        let until = self.hud_stop_until.lock().map(|g| *g).unwrap_or(0.0);
        now_unix_secs() < until
    }

    pub fn check_not_stopped(&self) -> Result<()> {
        if self.stop_flag.load(Ordering::Acquire) {
            return Err(anyhow::Error::new(EmergencyStopError(
                "已触发紧急停止（Emergency Stop）。如需继续操作，请先解除急停状态。".into(),
            )));
        }
        if self.hud.check_stop_clicked() {
            if let Ok(mut until) = self.hud_stop_until.lock() {
                *until = now_unix_secs() + 3.0;
            }
            self.record_history(
                "emergency_stop",
                json!({ "reason": "HUD / Double-Esc instant interrupt" }),
            );
            return Err(anyhow::Error::new(EmergencyStopError(
                "已触发即时急停（灵动岛停止 / 双击 Esc），本次 AI 操作已立即中止。".into(),
            )));
        }
        let until = self.hud_stop_until.lock().map(|g| *g).unwrap_or(0.0);
        if now_unix_secs() < until {
            return Err(anyhow::Error::new(EmergencyStopError(
                "已触发即时急停（灵动岛停止 / 双击 Esc），本次 AI 操作已立即中止。".into(),
            )));
        }
        if self.platform.check_global_stop_hotkey() {
            self.trigger_emergency_stop("Global Ctrl+Alt+Q emergency hotkey pressed");
            return Err(anyhow::Error::new(EmergencyStopError(
                "已触发全局快捷键急停（Ctrl+Alt+Q）。".into(),
            )));
        }
        Ok(())
    }

    fn record_history(&self, action: &str, detail: Value) {
        let mut obj = match detail {
            Value::Object(m) => m,
            other => {
                let mut m = serde_json::Map::new();
                m.insert("detail".into(), other);
                m
            }
        };
        obj.insert(
            "time".into(),
            json!((now_unix_secs() * 1000.0).round() / 1000.0),
        );
        obj.insert("action".into(), json!(action));
        if let Ok(mut q) = self.history.lock() {
            if q.len() >= 120 {
                q.pop_front();
            }
            q.push_back(Value::Object(obj));
        }
    }

    pub fn get_recent_history(&self, limit: usize) -> Vec<Value> {
        let Ok(q) = self.history.lock() else {
            return Vec::new();
        };
        let n = q.len();
        let skip = n.saturating_sub(limit);
        q.iter().skip(skip).cloned().collect()
    }

    // ------------------------------------------------------------------
    // Session Pool Helpers (Per-Session Locks -> Zero Global Bottleneck)
    // ------------------------------------------------------------------
    fn normalize_session_id(session_id: Option<&str>) -> String {
        let trimmed = session_id.unwrap_or("default").trim();
        if trimmed.is_empty() {
            "default".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn get_or_create_session(&self, session_id: Option<&str>) -> Arc<WindowSession> {
        let sid = Self::normalize_session_id(session_id);
        if let Ok(map) = self.sessions.read() {
            if let Some(sess) = map.get(&sid) {
                return Arc::clone(sess);
            }
        }
        let mut map = self.sessions.write().unwrap();
        Arc::clone(
            map.entry(sid.clone())
                .or_insert_with(|| Arc::new(WindowSession::new(sid))),
        )
    }

    fn sessions_count(&self) -> usize {
        self.sessions.read().map(|m| m.len()).unwrap_or(1)
    }

    fn get_cdp(&self, window_id: &str) -> Option<Arc<CdpSession>> {
        self.cdp_sessions
            .read()
            .ok()
            .and_then(|m| m.get(window_id).cloned())
    }

    async fn run_blocking<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Arc<dyn PlatformBackend>) -> T + Send + 'static,
        T: Send + 'static,
    {
        let backend = Arc::clone(&self.platform);
        tokio::task::spawn_blocking(move || f(backend))
            .await
            .map_err(|e| anyhow!("blocking platform task panicked: {e}"))
    }

    pub async fn bound_window_id(&self, session_id: Option<&str>) -> Option<String> {
        let sess = self.get_or_create_session(session_id);
        let guard = sess.inner.lock().await;
        guard.bound_window_id.clone()
    }

    pub async fn cached_elements(
        &self,
        session_id: Option<&str>,
        limit: usize,
    ) -> Vec<UiElementInfo> {
        let sess = self.get_or_create_session(session_id);
        let guard = sess.inner.lock().await;
        guard.cached_elements.iter().take(limit).cloned().collect()
    }

    // ------------------------------------------------------------------
    // Window Inventory & HUD Metadata
    // ------------------------------------------------------------------
    async fn fetch_all_windows(&self) -> Vec<WindowInfo> {
        let mut wins = self
            .run_blocking(|p| p.list_windows())
            .await
            .unwrap_or_default();
        let existing_ids: HashSet<String> = wins.iter().map(|w| w.window_id.clone()).collect();

        let cdp_entries: Vec<(String, Arc<CdpSession>, u32)> = {
            let sessions = self.cdp_sessions.read().unwrap();
            let pids = self.cdp_pids.read().unwrap();
            sessions
                .iter()
                .map(|(wid, cdp)| {
                    (
                        wid.clone(),
                        Arc::clone(cdp),
                        pids.get(wid).copied().unwrap_or(0),
                    )
                })
                .collect()
        };

        for (wid, cdp, pid) in cdp_entries {
            if wid.starts_with("cdp-") && !existing_ids.contains(&wid) {
                let (vw, vh) = cdp.viewport_size();
                let raw_title = cdp.last_title();
                let title = if raw_title.is_empty() {
                    format!("后台静默通道 ({vw}x{vh})")
                } else {
                    raw_title.chars().take(52).collect()
                };
                wins.insert(
                    0,
                    WindowInfo {
                        window_id: wid,
                        pid,
                        app: "Chrome".to_string(),
                        title,
                        left: 0,
                        top: 0,
                        width: vw as i32,
                        height: vh as i32,
                        is_foreground: false,
                        is_minimized: false,
                    },
                );
            }
        }
        wins
    }

    async fn resolve_window_info(&self, window_id: &str) -> Option<WindowInfo> {
        let wid = window_id.trim();
        if wid.is_empty() {
            return None;
        }
        let cdp = self.get_cdp(wid);
        if wid.starts_with("cdp-") {
            if let Some(cdp) = cdp {
                let (vw, vh) = cdp.viewport_size();
                let pid = self
                    .cdp_pids
                    .read()
                    .ok()
                    .and_then(|m| m.get(wid).copied())
                    .unwrap_or(0);
                let raw_title = cdp.last_title();
                let title = if raw_title.is_empty() {
                    format!("后台静默通道 ({vw}x{vh})")
                } else {
                    raw_title.chars().take(52).collect()
                };
                return Some(WindowInfo {
                    window_id: wid.to_string(),
                    pid,
                    app: "Chrome".to_string(),
                    title,
                    left: 0,
                    top: 0,
                    width: vw as i32,
                    height: vh as i32,
                    is_foreground: false,
                    is_minimized: false,
                });
            }
            return None;
        }

        let wid_owned = wid.to_string();
        let mut win = self
            .run_blocking(move |p| p.get_window(&wid_owned))
            .await
            .ok()
            .flatten()?;
        if let Some(cdp) = cdp {
            let (vw, vh) = cdp.viewport_size();
            win.width = vw as i32;
            win.height = vh as i32;
        }
        Some(win)
    }

    async fn find_window_by_query(&self, query: &str) -> Option<WindowInfo> {
        let trimmed = query.trim();
        let ql = trimmed.to_lowercase();
        if ql.is_empty() {
            return None;
        }
        let wins = self.fetch_all_windows().await;
        wins.into_iter().find(|w| {
            w.window_id == trimmed
                || w.title.to_lowercase().contains(&ql)
                || w.app.to_lowercase().contains(&ql)
        })
    }

    async fn get_hud_metadata(&self, window_id: Option<&str>) -> HudTargetMeta {
        let wid = window_id.unwrap_or("").trim();
        let mut meta = HudTargetMeta {
            window_id_int: wid.parse::<u32>().unwrap_or(0),
            ..Default::default()
        };
        if wid.is_empty() {
            return meta;
        }

        let now = now_unix_secs();
        if let Ok(cache) = self.hud_meta_cache.read() {
            if let Some((ts, cached)) = cache.get(wid) {
                if now - *ts < 1.2 {
                    return cached.clone();
                }
            }
        }

        if !wid.starts_with("cdp-") {
            if let Some(win) = self.resolve_window_info(wid).await {
                meta.pid = win.pid;
                meta.app = if !win.app.is_empty() {
                    win.app
                } else if !win.title.is_empty() {
                    win.title
                } else {
                    "应用窗口".to_string()
                };
                if win.width > 20 && win.height > 20 {
                    meta.bounds = Some([
                        win.left as f64,
                        win.top as f64,
                        win.width as f64,
                        win.height as f64,
                    ]);
                }
            }
        }

        if meta.pid == 0 {
            if let Ok(pids) = self.cdp_pids.read() {
                if let Some(&pid) = pids.get(wid) {
                    meta.pid = pid;
                }
            }
        }

        if let Some(cdp) = self.get_cdp(wid) {
            if meta.app.is_empty() {
                meta.app = "Chrome".to_string();
            }
            if let Some(m) = cdp.get_window_screen_metrics().await {
                meta.bounds = Some([m.sx, m.sy, m.ow, m.oh]);
                meta.inset_top = m.inset_top;
                meta.content_size = Some([m.iw, m.ih]);
            }
        }

        if let Ok(mut cache) = self.hud_meta_cache.write() {
            cache.insert(wid.to_string(), (now, meta.clone()));
        }
        meta
    }

    #[allow(clippy::too_many_arguments)]
    async fn emit_hud_for_window(
        &self,
        text: &str,
        phase: &str,
        kind: Option<&str>,
        badge: &str,
        nx: Option<f64>,
        ny: Option<f64>,
        window_id: Option<&str>,
        done: bool,
        latency_ms: Option<f64>,
        parallel_lanes: Option<usize>,
    ) {
        let meta = self.get_hud_metadata(window_id).await;
        let lanes = parallel_lanes.unwrap_or_else(|| self.active_parallel_lanes.load(Ordering::Relaxed));
        if let (Some(k), Some(x), Some(y)) = (kind, nx, ny) {
            self.hud
                .notify_cursor(x, y, k, badge, text, phase, Some(&meta), latency_ms, lanes);
        } else {
            self.hud
                .notify_status(text, phase, Some(&meta), done, None, latency_ms, lanes);
        }
    }

    async fn resolve_active_silent_window(
        &self,
        explicit_window_id: Option<&str>,
        inner: &mut SessionInner,
    ) -> Option<WindowInfo> {
        if let Some(ewid) = explicit_window_id.map(str::trim).filter(|s| !s.is_empty()) {
            return self.resolve_window_info(ewid).await;
        }
        if inner.execution_mode == "silent_window" {
            if let Some(ref bwid) = inner.bound_window_id {
                let win = self.resolve_window_info(bwid).await;
                if win.is_none() {
                    inner.bound_window_id = None;
                    inner.watching_window = false;
                }
                return win;
            }
        }
        None
    }

    async fn set_window_visibility_internal(&self, window_id: &str, watch: bool) -> bool {
        let wid = window_id.trim();
        if wid.is_empty() {
            return false;
        }
        let cdp = self.get_cdp(wid);
        if let Some(ref cdp_sess) = cdp {
            if watch {
                let _ = cdp_sess.bring_to_front().await;
                let host = self.cdp_host_wid.read().ok().and_then(|g| g.clone());
                if wid.starts_with("cdp-") {
                    if let Some(host_wid) = host {
                        return self
                            .run_blocking(move |p| p.set_visibility(&host_wid, true))
                            .await
                            .unwrap_or(false);
                    }
                }
            }
        }
        if wid.starts_with("cdp-") {
            if !watch {
                let host = self.cdp_host_wid.read().ok().and_then(|g| g.clone());
                if let Some(host_wid) = host {
                    return self
                        .run_blocking(move |p| p.set_visibility(&host_wid, false))
                        .await
                        .unwrap_or(false);
                }
            }
            return cdp.is_some();
        }
        let wid_owned = wid.to_string();
        self.run_blocking(move |p| p.set_visibility(&wid_owned, watch))
            .await
            .unwrap_or(false)
    }

    async fn detect_auth_gate_internal(&self, window_id: Option<&str>) -> AuthGate {
        let Some(wid) = window_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return AuthGate::default();
        };
        if let Some(cdp) = self.get_cdp(wid) {
            return cdp.detect_auth_gate().await;
        }
        AuthGate::default()
    }

    // ------------------------------------------------------------------
    // Public Session & Window Management API
    // ------------------------------------------------------------------
    pub async fn list_windows(&self) -> Vec<Value> {
        self.fetch_all_windows()
            .await
            .into_iter()
            .map(|w| w.to_display_json())
            .collect()
    }

    pub async fn list_sessions(&self) -> Vec<Value> {
        let all: Vec<Arc<WindowSession>> = self
            .sessions
            .read()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        let mut out = Vec::with_capacity(all.len());
        for s in all {
            let snap = {
                let g = s.inner.lock().await;
                g.clone()
            };
            let win = if let Some(ref wid) = snap.bound_window_id {
                self.resolve_window_info(wid).await
            } else {
                None
            };
            out.push(json!({
                "session_id": snap.session_id,
                "execution_mode": snap.execution_mode,
                "bound_window_id": snap.bound_window_id,
                "window": win.map(|w| w.to_display_json()),
                "watching_window": snap.watching_window,
                "cursor": { "x": snap.virtual_cursor_norm.0, "y": snap.virtual_cursor_norm.1 },
                "last_frame_hash": snap.last_frame_hash,
            }));
        }
        out
    }

    pub async fn close_session(&self, session_id: &str) -> Result<Value> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Ok(json!({ "ok": false, "error": "session_id is required" }));
        }
        let target_sess = {
            let mut map = self.sessions.write().unwrap();
            if sid == "default" {
                map.get("default").cloned()
            } else {
                map.remove(sid)
            }
        };
        let Some(sess) = target_sess else {
            return Ok(json!({ "ok": false, "error": format!("Unknown session: {sid}") }));
        };
        let wid = {
            let mut inner = sess.inner.lock().await;
            let prev = inner.bound_window_id.take();
            inner.cached_elements.clear();
            inner.last_frame_hash.clear();
            inner.watching_window = false;
            prev
        };
        let closed_cdp_target = if let Some(ref w) = wid {
            self.close_lane_internal(w).await
        } else {
            false
        };
        Ok(json!({
            "ok": true,
            "session_id": sid,
            "closed_window_id": wid,
            "closed_cdp_target": closed_cdp_target,
        }))
    }

    async fn frontmost_native_window(&self) -> Option<WindowInfo> {
        let wins = self
            .run_blocking(|p| p.list_windows())
            .await
            .unwrap_or_default();
        wins.iter()
            .find(|w| w.is_foreground)
            .cloned()
            .or_else(|| wins.into_iter().next())
    }

    pub async fn close_all_parallel_sessions(&self) -> Result<Value> {
        let sids: Vec<String> = self
            .sessions
            .read()
            .map(|m| m.keys().filter(|k| k.as_str() != "default").cloned().collect())
            .unwrap_or_default();
        let mut closed = Vec::with_capacity(sids.len());
        for sid in sids {
            if let Ok(r) = self.close_session(&sid).await {
                closed.push(r);
            }
        }
        // If no CDP tabs remain open, cleanly terminate our spawned silent-browser-profile process
        // so zero stray silent browser windows linger on the user's desktop.
        let no_cdp_left = self
            .cdp_sessions
            .read()
            .map(|m| m.is_empty())
            .unwrap_or(true);
        let mut browser_stopped = false;
        if no_cdp_left {
            let pid = self.cdp_browser_pid.swap(0, Ordering::SeqCst);
            if pid > 0 {
                #[cfg(unix)]
                {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGTERM);
                    }
                    browser_stopped = true;
                }
            }
            if let Ok(mut p) = self.cdp_port.write() {
                *p = None;
            }
            if let Ok(mut hw) = self.cdp_host_wid.write() {
                *hw = None;
            }
        }
        Ok(json!({
            "ok": true,
            "closed_count": closed.len(),
            "closed": closed,
            "browser_stopped": browser_stopped,
        }))
    }

    pub async fn get_session_state(&self, session_id: Option<&str>) -> Value {
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        let win = if let Some(ref wid) = inner.bound_window_id {
            let found = self.resolve_window_info(wid).await;
            if found.is_none() {
                inner.bound_window_id = None;
                inner.watching_window = false;
            }
            found
        } else {
            None
        };
        inner.to_state_json(win.as_ref(), self.sessions_count())
    }

    pub async fn set_execution_mode(
        &self,
        mode: &str,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let cleaned = mode.trim().to_ascii_lowercase();
        if cleaned != "silent_window" && cleaned != "foreground_live" {
            return Err(anyhow!(
                "execution_mode 仅支持 'silent_window' 或 'foreground_live'"
            ));
        }
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.execution_mode = cleaned.clone();
        inner.last_used_ts = now_unix_secs();
        self.record_history(
            "set_mode",
            json!({ "session_id": inner.session_id, "execution_mode": cleaned }),
        );
        let win = if let Some(ref wid) = inner.bound_window_id {
            self.resolve_window_info(wid).await
        } else {
            None
        };
        Ok(inner.to_state_json(win.as_ref(), self.sessions_count()))
    }

    pub async fn bind_window(
        &self,
        window_id_or_query: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let query = window_id_or_query.unwrap_or("").trim();
        if query.is_empty()
            || query.eq_ignore_ascii_case("none")
            || query.eq_ignore_ascii_case("desktop")
            || query == "0"
        {
            inner.bound_window_id = None;
            inner.watching_window = false;
            inner.cached_elements.clear();
            inner.last_frame_hash.clear();
            let mut state = inner.to_state_json(None, self.sessions_count());
            if let Some(m) = state.as_object_mut() {
                m.insert("ok".into(), json!(true));
                m.insert("bound_window".into(), Value::Null);
            }
            return Ok(state);
        }

        let win = match self.resolve_window_info(query).await {
            Some(w) => w,
            None => match self.find_window_by_query(query).await {
                Some(w) => w,
                None => {
                    return Ok(json!({
                        "ok": false,
                        "error": format!("未找到匹配的窗口: {query}"),
                    }));
                }
            },
        };

        inner.bound_window_id = Some(win.window_id.clone());
        inner.virtual_cursor_norm = (500, 500);
        inner.last_frame_hash.clear();
        inner.cached_elements.clear();

        // Pre-warm ScreenCaptureKit stream immediately so the very first screenshot is <5ms!
        if self.get_cdp(&win.window_id).is_none() {
            let wid_warm = win.window_id.clone();
            let _ = self
                .run_blocking(move |p| p.warm_stream(Some(&wid_warm), 1))
                .await;
        }
        if inner.execution_mode == "silent_window" && !inner.watching_window {
            let _ = self
                .set_window_visibility_internal(&win.window_id, false)
                .await;
        }

        let label = if !win.app.is_empty() {
            win.app.clone()
        } else {
            win.title.chars().take(16).collect()
        };
        inner.watching_window = self.hud.is_watching(inner.watching_window);
        self.emit_hud_for_window(
            &format!("已锁定 {label}"),
            "work",
            None,
            "AI",
            None,
            None,
            Some(&win.window_id),
            false,
            None,
            None,
        )
        .await;
        self.record_history(
            "bind_window",
            json!({
                "session_id": inner.session_id,
                "window_id": win.window_id,
                "title": win.title,
            }),
        );

        let mut state = inner.to_state_json(Some(&win), self.sessions_count());
        if let Some(m) = state.as_object_mut() {
            m.insert("ok".into(), json!(true));
        }
        Ok(state)
    }

    pub async fn unbind_window(&self, session_id: Option<&str>) -> Result<Value> {
        self.bind_window(None, session_id).await
    }

    pub async fn set_watch_window(
        &self,
        watch: bool,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        let wid = window_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| inner.bound_window_id.clone());

        let Some(wid) = wid else {
            return Ok(json!({
                "ok": false,
                "error": "当前尚未绑定目标窗口，无法切换窗口前后台",
            }));
        };

        let ok = self.set_window_visibility_internal(&wid, watch).await;
        inner.watching_window = watch && ok;
        let win = self.resolve_window_info(&wid).await;
        let meta = self.get_hud_metadata(Some(&wid)).await;
        let app_label = win
            .as_ref()
            .map(|w| w.app.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("目标窗口");
        let text = format!(
            "{} · {}",
            if watch {
                "正在前台展示"
            } else {
                "已切回后台静默"
            },
            app_label
        );
        self.hud.notify_watch(watch, &text, Some(&meta));
        self.record_history(
            "watch_window",
            json!({ "window_id": wid, "watch": watch, "ok": ok }),
        );
        Ok(json!({
            "ok": ok,
            "watch": inner.watching_window,
            "window_id": wid,
            "window": win.map(|w| w.to_display_json()),
        }))
    }

    // ------------------------------------------------------------------
    // True 10-Way Parallel Silent Browser & App Launcher
    // ------------------------------------------------------------------
    fn looks_like_url(cleaned: &str) -> bool {
        let has_scheme = cleaned.split_once("://").map_or(false, |(scheme, _)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                && scheme.chars().next().unwrap().is_ascii_alphabetic()
        });
        if has_scheme {
            return true;
        }
        cleaned.contains('.')
            && !cleaned.contains(' ')
            && !Path::new(cleaned).exists()
            && !cleaned.starts_with('/')
            && !cleaned.starts_with("./")
            && !cleaned.starts_with("../")
    }

    fn normalize_url_target(cleaned: &str) -> (bool, String) {
        if Self::looks_like_url(cleaned) {
            if cleaned.contains("://") {
                (true, cleaned.to_string())
            } else {
                (true, format!("https://{cleaned}"))
            }
        } else {
            (false, cleaned.to_string())
        }
    }

    fn safe_profile_slot(session_id: &str) -> String {
        let mut out: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(24)
            .collect();
        if out.is_empty() {
            out.push_str("default");
        }
        out
    }

    async fn spawn_parallel_cdp_lane(
        &self,
        port: u16,
        url: &str,
        watch: bool,
    ) -> Option<Value> {
        let created = CdpSession::create_target(port, url, Duration::from_secs(2))
            .await
            .ok()?;
        let tid = if created.id.is_empty() {
            format!("{}", (now_unix_secs() * 1000.0) as u64)
        } else {
            created.id.clone()
        };
        let cdp_sess = Arc::new(CdpSession::new(
            port,
            Some(tid.clone()),
            Some(created.web_socket_debugger_url.clone()),
        ));
        if !cdp_sess.wait_until_ready(Duration::from_secs(2)).await {
            return None;
        }
        let tid_short: String = tid.chars().take(8).collect();
        let wid_key = format!("cdp-{port}-{tid_short}");
        {
            let mut map = self.cdp_sessions.write().unwrap();
            map.insert(wid_key.clone(), cdp_sess);
        }
        let browser_pid = self.cdp_browser_pid.load(Ordering::Relaxed);
        if browser_pid > 0 {
            let mut pids = self.cdp_pids.write().unwrap();
            pids.insert(wid_key.clone(), browser_pid);
        }
        let win = self.resolve_window_info(&wid_key).await;
        Some(json!({
            "ok": true,
            "target": url,
            "watch": watch,
            "cdp_attached": true,
            "parallel_lane": true,
            "window": win.map(|w| w.to_display_json()),
            "window_id": wid_key,
        }))
    }

    async fn launch_silent_window(
        &self,
        target: &str,
        watch: bool,
        wait_timeout: f64,
        new_lane: bool,
        isolated_profile: bool,
        session_id: &str,
        existing_window_id: Option<&str>,
    ) -> Result<Value> {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Ok(json!({ "ok": false, "error": "Target is empty" }));
        }
        let (is_url, cleaned) = Self::normalize_url_target(trimmed);

        // 1. Fast reuse of caller's existing CDP lane when not requesting a new lane
        if is_url && !new_lane && !isolated_profile {
            let reuse_wid = existing_window_id
                .map(str::to_string)
                .or_else(|| self.cdp_sessions.read().ok().and_then(|m| m.keys().next().cloned()));
            if let Some(wid) = reuse_wid {
                if let Some(existing_cdp) = self.get_cdp(&wid) {
                    if existing_cdp.navigate(&cleaned).await.is_ok() {
                        if let Some(win) = self.resolve_window_info(&wid).await {
                            return Ok(json!({
                                "ok": true,
                                "target": cleaned,
                                "watch": watch,
                                "cdp_attached": true,
                                "parallel_lane": false,
                                "window": win.to_display_json(),
                                "window_id": wid,
                            }));
                        }
                    } else if let Ok(mut map) = self.cdp_sessions.write() {
                        map.remove(&wid);
                    }
                }
            }
        }

        // 2. ULTRA-FAST 10-WAY PARALLEL LANE SPAWN (<60ms!) inside running CDP browser
        if is_url && !isolated_profile {
            let existing_port = self.cdp_port.read().ok().and_then(|g| *g);
            if let Some(port) = existing_port {
                if let Some(res) = self.spawn_parallel_cdp_lane(port, &cleaned, watch).await {
                    return Ok(res);
                }
            }
        }

        // 3. Cold browser/app launch (serialized with `cdp_launch_lock` so 10 concurrent cold lanes
        //    only start ONE Chromium process and the other 9 spawn instant targets!)
        let _launch_guard = self.cdp_launch_lock.lock().await;

        if is_url && !isolated_profile {
            let existing_port = self.cdp_port.read().ok().and_then(|g| *g);
            if let Some(port) = existing_port {
                if let Some(res) = self.spawn_parallel_cdp_lane(port, &cleaned, watch).await {
                    return Ok(res);
                }
            }
        }

        let before_ids: HashSet<String> = self
            .fetch_all_windows()
            .await
            .into_iter()
            .map(|w| w.window_id)
            .collect();

        let profile_base = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".gemini")
            .join("agy-computer-use");
        let profile_dir = if isolated_profile {
            profile_base.join(format!(
                "silent-browser-profile-{}",
                Self::safe_profile_slot(session_id)
            ))
        } else {
            profile_base.join("silent-browser-profile")
        };

        let mut cdp_port: Option<u16> = None;
        let mut chromium_flags: Vec<String> = Vec::new();
        let browser_bin = if is_url { find_browser_binary() } else { None };

        if is_url {
            if let Some(ref bin) = browser_bin {
                if !bin.to_ascii_lowercase().contains("firefox") {
                    if let Ok(port) = allocate_free_port() {
                        cdp_port = Some(port);
                        chromium_flags = vec![
                            format!("--user-data-dir={}", profile_dir.display()),
                            format!("--remote-debugging-port={port}"),
                            "--remote-allow-origins=*".to_string(),
                            "--no-first-run".to_string(),
                            "--no-default-browser-check".to_string(),
                            "--disable-background-timer-throttling".to_string(),
                            "--disable-renderer-backgrounding".to_string(),
                            "--disable-backgrounding-occluded-windows".to_string(),
                            "--window-size=1280,840".to_string(),
                            "--new-window".to_string(),
                            cleaned.clone(),
                        ];
                    }
                }
            }
        }

        let spawned_pid = spawn_os_target(
            &cleaned,
            is_url,
            watch,
            browser_bin.as_deref(),
            &profile_dir,
            &chromium_flags,
        )?;

        let mut detected: Option<WindowInfo> = None;
        let mut cdp_attached = false;

        if let Some(port) = cdp_port {
            let cdp_sess = Arc::new(CdpSession::new(port, None, None));
            if cdp_sess
                .wait_until_ready(Duration::from_secs_f64(wait_timeout.clamp(0.5, 4.5)))
                .await
            {
                cdp_attached = true;
                if !isolated_profile {
                    if let Ok(mut g) = self.cdp_port.write() {
                        *g = Some(port);
                    }
                }
                let eff_pid = match spawned_pid {
                    Some(p) if p > 0 => p,
                    _ => tokio::task::spawn_blocking(move || find_cdp_browser_pid(port))
                        .await
                        .unwrap_or(0),
                };
                if eff_pid > 0 && !isolated_profile {
                    self.cdp_browser_pid.store(eff_pid, Ordering::Relaxed);
                }

                // Resolve host OS window ID for Watch toggle alignment
                let wins = self.fetch_all_windows().await;
                let host_win = wins.into_iter().find(|w| {
                    (eff_pid > 0 && w.pid == eff_pid)
                        || (!before_ids.contains(&w.window_id)
                            && w.app.to_ascii_lowercase().contains("chrome"))
                });
                if let Some(hw) = host_win {
                    if !isolated_profile {
                        if let Ok(mut g) = self.cdp_host_wid.write() {
                            *g = Some(hw.window_id.clone());
                        }
                    }
                }

                let tid_short: String = cdp_sess
                    .target_id()
                    .unwrap_or_else(|| "main".to_string())
                    .chars()
                    .take(8)
                    .collect();
                let wid_key = format!("cdp-{port}-{tid_short}");
                {
                    let mut map = self.cdp_sessions.write().unwrap();
                    map.insert(wid_key.clone(), cdp_sess);
                }
                if eff_pid > 0 {
                    let mut pids = self.cdp_pids.write().unwrap();
                    pids.insert(wid_key.clone(), eff_pid);
                }
                detected = self.resolve_window_info(&wid_key).await;
            }
        } else {
            let deadline = Instant::now() + Duration::from_secs_f64(wait_timeout.max(0.3));
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let wins = self.fetch_all_windows().await;
                for w in wins {
                    if spawned_pid.map_or(false, |p| p > 0 && w.pid == p)
                        || !before_ids.contains(&w.window_id)
                    {
                        detected = Some(w);
                        break;
                    }
                }
                if detected.is_some() {
                    break;
                }
            }
            if let Some(ref w) = detected {
                let wid_warm = w.window_id.clone();
                let _ = self
                    .run_blocking(move |p| p.warm_stream(Some(&wid_warm), 1))
                    .await;
            }
        }

        if let Some(ref w) = detected {
            if !watch && !w.window_id.starts_with("cdp-") {
                let _ = self.set_window_visibility_internal(&w.window_id, false).await;
            }
        }

        Ok(json!({
            "ok": true,
            "target": cleaned,
            "watch": watch,
            "cdp_attached": cdp_attached,
            "parallel_lane": false,
            "window": detected.as_ref().map(|w| w.to_display_json()),
            "window_id": detected.as_ref().map(|w| w.window_id.clone()),
        }))
    }

    pub async fn open_target(
        &self,
        target: &str,
        silent: Option<bool>,
        watch: Option<bool>,
        session_id: Option<&str>,
        new_lane: bool,
        isolated_profile: bool,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let cleaned = target.trim();
        if cleaned.is_empty() {
            return Ok(json!({ "ok": false, "error": "Target is empty" }));
        }

        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let use_silent = silent.unwrap_or_else(|| inner.execution_mode == "silent_window");
        if use_silent {
            inner.watching_window = self.hud.is_watching(inner.watching_window);
            let want_watch = watch.unwrap_or(inner.watching_window);
            let short_target: String = cleaned
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or(cleaned)
                .chars()
                .take(28)
                .collect();

            self.hud.notify_status(
                &format!("正在后台打开 {short_target}..."),
                "open",
                None,
                false,
                None,
                None,
                self.active_parallel_lanes.load(Ordering::Relaxed),
            );

            // Auto-open a parallel CDP lane when a non-default session opens a target without its own window!
            let want_new_lane =
                new_lane || (inner.session_id != "default" && inner.bound_window_id.is_none());

            let res = self
                .launch_silent_window(
                    cleaned,
                    want_watch,
                    4.0,
                    want_new_lane,
                    isolated_profile,
                    &inner.session_id,
                    inner.bound_window_id.as_deref(),
                )
                .await?;

            let mut auth_gate_val: Option<Value> = None;
            if let Some(wid) = res.get("window_id").and_then(|v| v.as_str()) {
                inner.bound_window_id = Some(wid.to_string());
                inner.virtual_cursor_norm = (500, 500);
                inner.last_frame_hash.clear();
                inner.cached_elements.clear();

                let gate = self.detect_auth_gate_internal(Some(wid)).await;
                if gate.needed {
                    let meta = self.get_hud_metadata(Some(wid)).await;
                    let gate_title = if gate.title.is_empty() {
                        format!("需要登录授权 · {short_target}")
                    } else {
                        gate.title.clone()
                    };
                    let gate_reason = if gate.reason.is_empty() {
                        "请在弹出窗口完成扫码/登录，完成后自动切回后台".to_string()
                    } else {
                        gate.reason.clone()
                    };
                    self.hud
                        .notify_auth(&gate_title, &gate_reason, true, Some(&meta));
                    auth_gate_val = Some(serde_json::to_value(&gate).unwrap_or(Value::Null));
                } else {
                    self.emit_hud_for_window(
                        &format!("后台就绪 · {short_target}"),
                        "open",
                        Some("move"),
                        "AI",
                        Some(500.0),
                        Some(500.0),
                        Some(wid),
                        false,
                        None,
                        None,
                    )
                    .await;
                }
            }

            self.record_history(
                "open_silent",
                json!({
                    "session_id": inner.session_id,
                    "target": cleaned,
                    "window_id": res.get("window_id"),
                }),
            );
            return Ok(json!({
                "ok": true,
                "action": "open",
                "silent": true,
                "session_id": inner.session_id,
                "target": res.get("target").and_then(|v| v.as_str()).unwrap_or(cleaned),
                "window_id": res.get("window_id"),
                "window": res.get("window"),
                "parallel_lane": res.get("parallel_lane").and_then(|v| v.as_bool()).unwrap_or(false),
                "auth_gate": auth_gate_val,
            }));
        }

        // Foreground open
        let _ = spawn_os_target(
            cleaned,
            Self::looks_like_url(cleaned),
            true,
            None,
            Path::new("."),
            &[],
        );
        Ok(json!({
            "ok": true,
            "action": "open",
            "silent": false,
            "session_id": inner.session_id,
            "target": cleaned,
        }))
    }

    // ------------------------------------------------------------------
    // Structured UI Snapshot (CDP DOM / macOS AX+Vision OCR / Win32)
    // ------------------------------------------------------------------
    async fn snapshot_ui_internal(
        &self,
        window_id: &str,
        max_items: usize,
        include_static_text: bool,
    ) -> Value {
        let wid = window_id.trim();
        if wid.is_empty() {
            return json!({ "ok": false, "error": "No bound window", "elements": [] });
        }
        if let Some(cdp) = self.get_cdp(wid) {
            let t0 = Instant::now();
            let probe = cdp.probe_page_state(max_items, true).await;
            let elapsed_ms = round1(t0.elapsed().as_secs_f64() * 1000.0);
            let auth_gate = if probe.auth_gate.needed {
                serde_json::to_value(&probe.auth_gate).ok()
            } else {
                None
            };
            return json!({
                "ok": true,
                "backend": "cdp_dom",
                "source": "cdp_dom",
                "window_id": wid,
                "url": probe.url,
                "title": probe.title,
                "ui_hash": probe.dom_hash,
                "dom_hash": probe.dom_hash,
                "focused_ref": probe.focused_ref,
                "auth_gate": auth_gate,
                "used_vision_ocr": false,
                "ocr_used": false,
                "ocr_cached": false,
                "count": probe.elements.len(),
                "elapsed_ms": elapsed_ms,
                "elements": probe.elements,
            });
        }

        let wid_owned = wid.to_string();
        let snap = self
            .run_blocking(move |p| p.ax_snapshot(&wid_owned, max_items, include_static_text))
            .await
            .unwrap_or_default();

        let backend = if !snap.source.is_empty() {
            snap.source.clone()
        } else if snap.ocr_used {
            "macos_ax_vision".to_string()
        } else {
            "macos_ax".to_string()
        };
        let ui_hash = if !snap.frame_hash.is_empty() {
            snap.frame_hash.clone()
        } else {
            snap.dom_hash.clone()
        };
        json!({
            "ok": snap.ok,
            "backend": backend,
            "source": snap.source,
            "window_id": wid,
            "url": snap.url,
            "title": snap.title,
            "ui_hash": ui_hash,
            "frame_hash": snap.frame_hash,
            "focused_ref": snap.focused_ref.unwrap_or_default(),
            "auth_gate": snap.auth_gate,
            "used_vision_ocr": snap.ocr_used,
            "ocr_used": snap.ocr_used,
            "ocr_cached": snap.ocr_cached,
            "count": snap.elements.len(),
            "elapsed_ms": round1(snap.elapsed_ms),
            "elements": snap.elements,
            "error": snap.error,
        })
    }

    async fn fetch_elements_unlocked(
        &self,
        window_id: &str,
        max_items: usize,
    ) -> Vec<UiElementInfo> {
        if let Some(cdp) = self.get_cdp(window_id) {
            return cdp.get_interactive_elements(max_items).await;
        }
        let wid_owned = window_id.to_string();
        self.run_blocking(move |p| p.ax_snapshot(&wid_owned, max_items, false).elements)
            .await
            .unwrap_or_default()
    }

    pub async fn get_window_elements(
        &self,
        window_id: Option<&str>,
        session_id: Option<&str>,
        max_items: usize,
    ) -> Result<Vec<UiElementInfo>> {
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        else {
            return Ok(Vec::new());
        };
        let elems = self.fetch_elements_unlocked(&win.window_id, max_items).await;
        inner.cached_elements = elems.clone();
        Ok(elems)
    }

    pub async fn snapshot(
        &self,
        window_id: Option<&str>,
        session_id: Option<&str>,
        max_items: usize,
        include_static_text: bool,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        else {
            let windows: Vec<Value> = self.list_windows().await.into_iter().take(12).collect();
            return Ok(json!({
                "ok": false,
                "error": "当前未绑定目标窗口，请先调用 computer_open_silent 或 computer_bind_window",
                "windows": windows,
            }));
        };

        let mut snap = self
            .snapshot_ui_internal(&win.window_id, max_items, include_static_text)
            .await;

        let elems: Vec<UiElementInfo> = snap
            .get("elements")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let elem_count = elems.len();
        inner.cached_elements = elems;

        let elapsed_ms = snap.get("elapsed_ms").and_then(|v| v.as_f64());
        if let Some(m) = snap.as_object_mut() {
            m.insert("session_id".into(), json!(inner.session_id));
            m.insert("app".into(), json!(win.app));
            let wtitle = m
                .get("title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| win.title.clone());
            m.insert("window_title".into(), json!(wtitle));
        }

        let app_lbl = if !win.app.is_empty() {
            win.app.as_str()
        } else {
            "窗口"
        };
        self.emit_hud_for_window(
            &format!("语义扫描 · {app_lbl} ({elem_count} 控件)"),
            "scan",
            None,
            "AI",
            None,
            None,
            Some(&win.window_id),
            false,
            elapsed_ms,
            None,
        )
        .await;

        Ok(snap)
    }

    // ------------------------------------------------------------------
    // Millisecond GPU Screenshot (SCK / CDP Raw JPEG) + Crop + if_changed
    // ------------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    pub async fn screenshot(
        &self,
        monitor_index: u32,
        draw_grid: bool,
        draw_cursor: bool,
        window_id: Option<&str>,
        force_desktop: bool,
        session_id: Option<&str>,
        crop: Option<[f64; 4]>,
        if_changed: bool,
        max_dim: Option<u32>,
        quality: Option<u8>,
    ) -> Result<CaptureResult> {
        self.check_not_stopped()?;
        let t0 = Instant::now();
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let target_win = if force_desktop {
            None
        } else {
            self.resolve_active_silent_window(window_id, &mut inner)
                .await
        };

        let cursor_norm = if target_win.is_some() {
            inner.virtual_cursor_norm
        } else {
            self.cursor_norm_desktop(monitor_index).await
        };

        let eff_max_dim = max_dim.unwrap_or(self.max_image_dim).max(128);
        let eff_quality = quality.unwrap_or(self.jpeg_quality).clamp(20, 95);
        let fresh_marker = inner.fresh_marker();
        let if_changed_hash = if if_changed && !inner.last_frame_hash.is_empty() {
            Some(inner.last_frame_hash.clone())
        } else {
            None
        };

        // Path A: CDP browser target
        if let Some(ref win) = target_win {
            if let Some(cdp) = self.get_cdp(&win.window_id) {
                let gate = cdp.detect_auth_gate().await;
                let auth_gate = if gate.needed { Some(gate) } else { None };

                // Zero-reencode raw JPEG fast lane when no overlay/crop needed
                if !draw_grid && !draw_cursor && crop.is_none() {
                    let dom_hash = cdp.last_dom_hash();
                    if if_changed
                        && !dom_hash.is_empty()
                        && if_changed_hash.as_deref() == Some(dom_hash.as_str())
                    {
                        let (vw, vh) = cdp.viewport_size();
                        let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
                        return Ok(CaptureResult {
                            jpeg_base64: String::new(),
                            image_width: vw,
                            image_height: vh,
                            logical_width: vw,
                            logical_height: vh,
                            monitor_index,
                            cursor_norm_x: cursor_norm.0,
                            cursor_norm_y: cursor_norm.1,
                            timestamp: now_unix_secs(),
                            execution_mode: "silent_window".into(),
                            window_id: Some(win.window_id.clone()),
                            window_title: win.title.clone(),
                            auth_gate,
                            frame_hash: dom_hash,
                            unchanged: true,
                            capture_ms: elapsed,
                            source: "cdp_raw_zero_reencode".into(),
                            session_id: inner.session_id.clone(),
                        });
                    }

                    let (b64, vw, vh) = cdp.capture_screenshot_raw(eff_quality).await?;
                    let fhash = cdp.last_dom_hash();
                    if !fhash.is_empty() {
                        inner.last_frame_hash = fhash.clone();
                    }
                    let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
                    let app_lbl = if !win.app.is_empty() {
                        win.app.as_str()
                    } else {
                        "浏览器"
                    };
                    self.emit_hud_for_window(
                        &format!("读取画面 · {app_lbl}"),
                        "scan",
                        None,
                        "AI",
                        None,
                        None,
                        Some(&win.window_id),
                        false,
                        Some(elapsed),
                        None,
                    )
                    .await;
                    return Ok(CaptureResult {
                        jpeg_base64: b64,
                        image_width: vw,
                        image_height: vh,
                        logical_width: vw,
                        logical_height: vh,
                        monitor_index,
                        cursor_norm_x: cursor_norm.0,
                        cursor_norm_y: cursor_norm.1,
                        timestamp: now_unix_secs(),
                        execution_mode: "silent_window".into(),
                        window_id: Some(win.window_id.clone()),
                        window_title: win.title.clone(),
                        auth_gate,
                        frame_hash: fhash,
                        unchanged: false,
                        capture_ms: elapsed,
                        source: "cdp_raw_zero_reencode".into(),
                        session_id: inner.session_id.clone(),
                    });
                }

                // CDP JPEG with grid / cursor / crop / tile hash via pure-Rust finalize_rgb_capture
                let (raw_bytes, vw, vh) = cdp.capture_screenshot_bytes(eff_quality).await?;
                let opts = CaptureOptions {
                    window_id: Some(win.window_id.clone()),
                    monitor: monitor_index,
                    max_dim: eff_max_dim,
                    quality: eff_quality,
                    draw_grid,
                    draw_cursor,
                    cursor_x: cursor_norm.0,
                    cursor_y: cursor_norm.1,
                    is_silent: true,
                    marker: fresh_marker,
                    crop,
                    if_changed_since_hash: if_changed_hash,
                };
                let title = win.title.clone();
                let mut cap = tokio::task::spawn_blocking(move || -> Result<CaptureResult> {
                    let img = image::load_from_memory(&raw_bytes)
                        .context("decode CDP screenshot bytes")?
                        .to_rgb8();
                    finalize_rgb_capture(img, &opts, vw, vh, title, "cdp_rust", t0)
                })
                .await
                .map_err(|e| anyhow!("CDP image task panicked: {e}"))??;

                cap.auth_gate = auth_gate;
                cap.session_id = inner.session_id.clone();
                cap.capture_ms = round1(t0.elapsed().as_secs_f64() * 1000.0);
                if !cap.frame_hash.is_empty() {
                    inner.last_frame_hash = cap.frame_hash.clone();
                }
                self.emit_hud_for_window(
                    &format!("读取画面 · {}", if !win.app.is_empty() { win.app.as_str() } else { "浏览器" }),
                    "scan",
                    None,
                    "AI",
                    None,
                    None,
                    Some(&win.window_id),
                    false,
                    Some(cap.capture_ms),
                    None,
                )
                .await;
                return Ok(cap);
            }
        }

        // Path B: Native PlatformBackend capture (macOS SCK hot ring buffer <5ms / Win32 / X11)
        let opts = CaptureOptions {
            window_id: target_win.as_ref().map(|w| w.window_id.clone()),
            monitor: monitor_index,
            max_dim: eff_max_dim,
            quality: eff_quality,
            draw_grid,
            draw_cursor,
            cursor_x: cursor_norm.0,
            cursor_y: cursor_norm.1,
            is_silent: target_win.is_some(),
            marker: fresh_marker,
            crop,
            if_changed_since_hash: if_changed_hash,
        };
        let mut cap = self.run_blocking(move |p| p.capture(&opts)).await??;
        cap.session_id = inner.session_id.clone();
        cap.capture_ms = round1(t0.elapsed().as_secs_f64() * 1000.0);
        cap.execution_mode = if target_win.is_some() {
            "silent_window".into()
        } else {
            "foreground_live".into()
        };
        if let Some(ref win) = target_win {
            cap.window_id = Some(win.window_id.clone());
            if cap.window_title.is_empty() {
                cap.window_title = win.title.clone();
            }
            if cap.logical_width == 0 {
                cap.logical_width = win.width.max(0) as u32;
                cap.logical_height = win.height.max(0) as u32;
            }
        }
        if !cap.frame_hash.is_empty() {
            inner.last_frame_hash = cap.frame_hash.clone();
        }
        if let Some(ref win) = target_win {
            let lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("读取画面 · {lbl}"),
                "scan",
                None,
                "AI",
                None,
                None,
                Some(&win.window_id),
                false,
                Some(cap.capture_ms),
                None,
            )
            .await;
        }
        Ok(cap)
    }

    // ------------------------------------------------------------------
    // Zero-Blind-Sleep Change-Gated Smart Settle
    // ------------------------------------------------------------------
    pub async fn change_baseline(
        &self,
        window_id: Option<&str>,
        session_id: Option<&str>,
        monitor_index: u32,
    ) -> ChangeBaseline {
        let eff_wid = match window_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(w) => Some(w.to_string()),
            None => self.bound_window_id(session_id).await,
        };
        if let Some(ref wid) = eff_wid {
            if let Some(cdp) = self.get_cdp(wid) {
                return ChangeBaseline {
                    dom_hash: cdp.last_dom_hash(),
                    load_ts: cdp.last_load_ts(),
                    timestamp: now_unix_secs(),
                    ..Default::default()
                };
            }
        }
        let wid_owned = eff_wid.clone();
        self.run_blocking(move |p| p.frame_sig(wid_owned.as_deref(), monitor_index))
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| ChangeBaseline {
                timestamp: now_unix_secs(),
                ..Default::default()
            })
    }

    pub async fn smart_settle(
        &self,
        baseline: &ChangeBaseline,
        window_id: Option<&str>,
        session_id: Option<&str>,
        monitor_index: u32,
        timeout_ms: f64,
    ) -> ChangeResult {
        let eff_wid = match window_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(w) => Some(w.to_string()),
            None => self.bound_window_id(session_id).await,
        };
        if let Some(ref wid) = eff_wid {
            if let Some(cdp) = self.get_cdp(wid) {
                return cdp
                    .wait_for_dom_change(&baseline.dom_hash, timeout_ms)
                    .await;
            }
        }
        if !baseline.frame_hash.is_empty() || !baseline.tiles.is_empty() {
            let wid_owned = eff_wid.clone();
            let base_clone = baseline.clone();
            if let Ok(res) = self
                .run_blocking(move |p| {
                    p.wait_change(
                        wid_owned.as_deref(),
                        monitor_index,
                        &base_clone,
                        timeout_ms,
                        20.0,
                    )
                })
                .await
            {
                return res;
            }
        }
        let fallback_ms = timeout_ms.clamp(10.0, 60.0);
        tokio::time::sleep(Duration::from_secs_f64(fallback_ms / 1000.0)).await;
        ChangeResult {
            changed: true,
            elapsed_ms: round1(fallback_ms),
            source: "fallback_settle".into(),
            ..Default::default()
        }
    }

    // ------------------------------------------------------------------
    // Monitor & Logical Coordinate Calibration
    // ------------------------------------------------------------------
    async fn list_monitors_internal(&self) -> Vec<MonitorGeometry> {
        let mons = self
            .run_blocking(|p| p.list_monitors())
            .await
            .unwrap_or_default();
        if mons.is_empty() {
            vec![MonitorGeometry {
                index: 1,
                left: 0,
                top: 0,
                width: 1440,
                height: 900,
                logical_left: 0.0,
                logical_top: 0.0,
                logical_width: 1440.0,
                logical_height: 900.0,
                scale_x: 1.0,
                scale_y: 1.0,
            }]
        } else {
            mons
        }
    }

    async fn get_monitor(&self, monitor_index: u32) -> MonitorGeometry {
        let mons = self.list_monitors_internal().await;
        mons.iter()
            .find(|m| m.index == monitor_index)
            .cloned()
            .unwrap_or_else(|| mons[0].clone())
    }

    async fn norm_to_screen(&self, norm_x: f64, norm_y: f64, monitor_index: u32) -> (f64, f64) {
        let mon = self.get_monitor(monitor_index).await;
        let nx = norm_x.clamp(0.0, 1000.0);
        let ny = norm_y.clamp(0.0, 1000.0);
        let mut sx =
            (mon.logical_left + (nx / 1000.0) * (mon.logical_width - 1.0).max(1.0)).round();
        let mut sy =
            (mon.logical_top + (ny / 1000.0) * (mon.logical_height - 1.0).max(1.0)).round();
        let left_edge = mon.logical_left.round();
        let top_edge = mon.logical_top.round();
        let right_edge = (mon.logical_left + mon.logical_width - 1.0).round();
        let bottom_edge = (mon.logical_top + mon.logical_height - 1.0).round();
        if (sx <= left_edge + 4.0 || sx >= right_edge - 4.0)
            && (sy <= top_edge + 4.0 || sy >= bottom_edge - 4.0)
        {
            sx = sx.clamp(left_edge + 5.0, (right_edge - 5.0).max(left_edge + 5.0));
            sy = sy.clamp(top_edge + 5.0, (bottom_edge - 5.0).max(top_edge + 5.0));
        }
        (sx, sy)
    }

    async fn cursor_norm_desktop(&self, monitor_index: u32) -> (i32, i32) {
        let mon = self.get_monitor(monitor_index).await;
        let (cx, cy) = self.run_blocking(|p| p.cursor_pos()).await.unwrap_or((0, 0));
        let nx = (((cx as f64 - mon.logical_left) / (mon.logical_width - 1.0).max(1.0)) * 1000.0)
            .round()
            .clamp(0.0, 1000.0) as i32;
        let ny = (((cy as f64 - mon.logical_top) / (mon.logical_height - 1.0).max(1.0)) * 1000.0)
            .round()
            .clamp(0.0, 1000.0) as i32;
        (nx, ny)
    }

    // ------------------------------------------------------------------
    // Semantic & Coordinate Input Actions (Click, Type, Key, Scroll, Drag, Move)
    // ------------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    async fn semantic_act_internal(
        &self,
        window_id: &str,
        target: &str,
        action: &str,
        text: Option<&str>,
        button: &str,
        clicks: u32,
        clear_first: bool,
        press_enter: bool,
        allow_stealth: bool,
    ) -> Value {
        let wid = window_id.trim();
        let t_clean = target.trim();
        if wid.is_empty() || t_clean.is_empty() {
            return json!({ "ok": false, "error": "Missing window_id or target" });
        }

        if let Some(cdp) = self.get_cdp(wid) {
            let res = if matches!(action, "type" | "fill" | "set_value") {
                cdp.type_semantic(t_clean, text.unwrap_or(""), clear_first, press_enter)
                    .await
            } else {
                cdp.click_semantic(t_clean, button, clicks).await
            };
            return json!({
                "ok": res.ok,
                "mode": res.mode,
                "method": res.mode,
                "ref": res.matched_ref,
                "name": res.matched_name,
                "role": res.matched_role,
                "x": res.x,
                "y": res.y,
                "elapsed_ms": res.elapsed_ms,
                "error": res.error,
            });
        }

        let is_ref = is_element_ref_token(t_clean);
        let ax_action = if matches!(action, "type" | "fill" | "set_value") {
            "set_value"
        } else if button == "right" {
            "show_menu"
        } else {
            "press"
        };
        let wid_owned = wid.to_string();
        let ref_arg = if is_ref {
            Some(t_clean.to_string())
        } else {
            None
        };
        let query_arg = if is_ref {
            None
        } else {
            Some(t_clean.to_string())
        };
        let action_owned = ax_action.to_string();
        let text_owned = text.map(str::to_string);

        let res = self
            .run_blocking(move |p| {
                p.ax_act(
                    &wid_owned,
                    ref_arg.as_deref(),
                    query_arg.as_deref(),
                    None,
                    &action_owned,
                    text_owned.as_deref(),
                    clear_first,
                    press_enter,
                    allow_stealth,
                )
            })
            .await;

        if let Ok(r) = res {
            if r.ok || r.error.is_some() {
                return json!({
                    "ok": r.ok,
                    "mode": r.mode,
                    "method": if r.mode.is_empty() { "AX" } else { r.mode.as_str() },
                    "ref": r.matched_ref,
                    "name": r.matched_name,
                    "role": r.matched_role,
                    "x": r.x,
                    "y": r.y,
                    "stealth_used": r.stealth_used,
                    "elapsed_ms": r.elapsed_ms,
                    "error": r.error,
                });
            }
        }

        json!({ "ok": false, "error": format!("Element not found: {t_clean}") })
    }

    pub async fn move_cursor(
        &self,
        x: f64,
        y: f64,
        monitor_index: u32,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let nx = x.clamp(0.0, 1000.0).round() as i32;
        let ny = y.clamp(0.0, 1000.0).round() as i32;

        if let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        {
            let res = if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.move_cursor(nx as f64, ny as f64).await?
            } else {
                let wid_owned = win.window_id.clone();
                self.run_blocking(move |p| p.silent_move(&wid_owned, nx as f64, ny as f64))
                    .await??
            };
            inner.virtual_cursor_norm = (nx, ny);
            let lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("移动光标 · {lbl}"),
                "work",
                Some("move"),
                "AI",
                Some(nx as f64),
                Some(ny as f64),
                Some(&win.window_id),
                false,
                None,
                None,
            )
            .await;
            return Ok(merge_json(
                json!({
                    "ok": true,
                    "action": "move",
                    "silent": true,
                    "window_id": win.window_id,
                    "x": nx,
                    "y": ny,
                }),
                res,
            ));
        }

        let _fg = self.fg_lock.lock().await;
        let (sx, sy) = self.norm_to_screen(nx as f64, ny as f64, monitor_index).await;
        self.run_blocking(move |p| p.fg_move(sx, sy)).await??;
        Ok(json!({
            "ok": true,
            "action": "move",
            "silent": false,
            "x": nx,
            "y": ny,
            "screen_x": sx as i32,
            "screen_y": sy as i32,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn click(
        &self,
        mut x: Option<f64>,
        mut y: Option<f64>,
        button: &str,
        clicks: u32,
        monitor_index: u32,
        window_id: Option<&str>,
        element_index: Option<usize>,
        target: Option<&str>,
        session_id: Option<&str>,
        stealth_focus: bool,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        if let Some(t) = target {
            self.check_high_risk_action("click", t)?;
        }
        let t0 = Instant::now();
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let btn = match button.trim().to_ascii_lowercase().as_str() {
            "right" => "right",
            "middle" => "middle",
            _ => "left",
        };
        let num_clicks = clicks.clamp(1, 3);
        let target_win = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await;

        // 1. Semantic target fast path (`@e12` or visible label like "发送" / "搜索")
        if let Some(ref win) = target_win {
            let sem_target = target
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    if x.is_none() {
                        element_index.map(|i| format!("e{i}"))
                    } else {
                        None
                    }
                });

            if let Some(sem_t) = sem_target {
                let res = self
                    .semantic_act_internal(
                        &win.window_id,
                        &sem_t,
                        "click",
                        None,
                        btn,
                        num_clicks,
                        false,
                        false,
                        stealth_focus,
                    )
                    .await;
                if res.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    let nx = res
                        .get("x")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32)
                        .unwrap_or(inner.virtual_cursor_norm.0);
                    let ny = res
                        .get("y")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32)
                        .unwrap_or(inner.virtual_cursor_norm.1);
                    inner.virtual_cursor_norm = (nx, ny);
                    inner.last_marker =
                        Some((nx, ny, format!("{btn}x{num_clicks}"), now_unix_secs()));
                    let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
                    let lbl: String = res
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&sem_t)
                        .chars()
                        .take(16)
                        .collect();
                    let method = res
                        .get("method")
                        .and_then(|v| v.as_str())
                        .unwrap_or("AX");
                    let app_lbl = if !win.app.is_empty() {
                        win.app.as_str()
                    } else {
                        "窗口"
                    };
                    self.emit_hud_for_window(
                        &format!("秒点「{lbl}」· {app_lbl}"),
                        "click",
                        Some(if btn == "right" { "right_click" } else { "click" }),
                        &format!("AI · {method}"),
                        Some(nx as f64),
                        Some(ny as f64),
                        Some(&win.window_id),
                        false,
                        Some(elapsed),
                        None,
                    )
                    .await;
                    self.record_history(
                        "semantic_click",
                        json!({
                            "window_id": win.window_id,
                            "target": sem_t,
                            "x": nx,
                            "y": ny,
                            "ms": elapsed,
                        }),
                    );
                    return Ok(merge_json(
                        json!({
                            "ok": true,
                            "action": "click",
                            "silent": true,
                            "window_id": win.window_id,
                            "x": nx,
                            "y": ny,
                            "button": btn,
                            "clicks": num_clicks,
                            "elapsed_ms": elapsed,
                        }),
                        res,
                    ));
                }
                if x.is_none() || y.is_none() {
                    let err_msg = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("not found");
                    return Err(anyhow!("未找到语义目标 '{sem_t}': {err_msg}"));
                }
            }
        } else if let Some(sem_t) = target.map(str::trim).filter(|s| !s.is_empty()) {
            if x.is_none() || y.is_none() {
                return Err(anyhow!(
                    "当前未绑定目标窗口，无法按语义目标 '{sem_t}' 点击；请先调用 computer_bind_window 或传入 window_id"
                ));
            }
        }

        // 2. Fallback element_index -> cached coords
        if let Some(idx) = element_index {
            if x.is_none() || y.is_none() {
                if inner.cached_elements.is_empty() {
                    if let Some(ref win) = target_win {
                        inner.cached_elements =
                            self.fetch_elements_unlocked(&win.window_id, 55).await;
                    }
                }
                if let Some(el) = inner.cached_elements.iter().find(|e| e.index == idx) {
                    x = Some(el.x as f64);
                    y = Some(el.y as f64);
                } else {
                    return Err(anyhow!(
                        "未找到编号为 #{idx} 的控件，请先调用 computer_snapshot 或传入 (x, y)"
                    ));
                }
            }
        }

        let nx = x
            .unwrap_or(inner.virtual_cursor_norm.0 as f64)
            .clamp(0.0, 1000.0)
            .round() as i32;
        let ny = y
            .unwrap_or(inner.virtual_cursor_norm.1 as f64)
            .clamp(0.0, 1000.0)
            .round() as i32;

        // 3. Silent coordinate click
        if let Some(ref win) = target_win {
            let res = if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.click(nx as f64, ny as f64, btn, num_clicks).await?
            } else {
                let wid_owned = win.window_id.clone();
                let btn_owned = btn.to_string();
                self.run_blocking(move |p| {
                    p.silent_click(
                        &wid_owned,
                        nx as f64,
                        ny as f64,
                        &btn_owned,
                        num_clicks,
                        stealth_focus,
                    )
                })
                .await??
            };
            if res.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                let err_msg = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("target window could not be activated");
                return Err(anyhow!("点击窗口 {} 失败: {err_msg}", win.window_id));
            }
            inner.virtual_cursor_norm = (nx, ny);
            inner.last_marker = Some((nx, ny, format!("{btn}x{num_clicks}"), now_unix_secs()));
            let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
            let (click_kind, click_label) = if btn == "right" {
                ("right_click", "右键")
            } else if num_clicks >= 2 {
                ("double_click", "双击")
            } else {
                ("click", "点击")
            };
            let app_lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("{click_label} · {app_lbl}"),
                "click",
                Some(click_kind),
                &format!("AI · {click_label}"),
                Some(nx as f64),
                Some(ny as f64),
                Some(&win.window_id),
                false,
                Some(elapsed),
                None,
            )
            .await;
            self.record_history(
                "silent_click",
                json!({ "window_id": win.window_id, "x": nx, "y": ny, "ms": elapsed }),
            );
            return Ok(merge_json(
                json!({
                    "ok": true,
                    "action": "click",
                    "silent": true,
                    "window_id": win.window_id,
                    "x": nx,
                    "y": ny,
                    "button": btn,
                    "clicks": num_clicks,
                    "elapsed_ms": elapsed,
                }),
                res,
            ));
        }

        // 4. Foreground desktop click (with before/after frontmost window change tracking!)
        let _fg = self.fg_lock.lock().await;
        let prev_fg = self.frontmost_native_window().await;
        let (sx, sy) = self.norm_to_screen(nx as f64, ny as f64, monitor_index).await;
        let btn_owned = btn.to_string();
        self.run_blocking(move |p| p.fg_click(sx, sy, &btn_owned, num_clicks))
            .await??;
        tokio::time::sleep(Duration::from_millis(55)).await;
        let after_fg = self.frontmost_native_window().await;
        let window_changed = match (&prev_fg, &after_fg) {
            (Some(a), Some(b)) => a.window_id != b.window_id || a.title != b.title,
            (None, Some(_)) => true,
            _ => false,
        };
        inner.last_marker = Some((nx, ny, format!("{btn}x{num_clicks}"), now_unix_secs()));
        let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
        self.record_history(
            "click",
            json!({ "x": nx, "y": ny, "button": btn, "clicks": num_clicks, "ms": elapsed }),
        );
        Ok(json!({
            "ok": true,
            "action": "click",
            "silent": false,
            "x": nx,
            "y": ny,
            "button": btn,
            "clicks": num_clicks,
            "screen_x": sx as i32,
            "screen_y": sy as i32,
            "elapsed_ms": elapsed,
            "window_changed": window_changed,
            "active_window": after_fg.map(|w| json!({
                "window_id": w.window_id,
                "app": w.app,
                "title": w.title,
            })),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn type_text(
        &self,
        text: &str,
        mut x: Option<f64>,
        mut y: Option<f64>,
        clear_first: bool,
        press_enter: bool,
        monitor_index: u32,
        window_id: Option<&str>,
        element_index: Option<usize>,
        target: Option<&str>,
        session_id: Option<&str>,
        stealth_focus: bool,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        self.check_high_risk_action("type", text)?;
        let t0 = Instant::now();
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let target_win = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await;

        // 1. Semantic target fill (`target="@e4"` or `target="搜索"`)
        if let Some(ref win) = target_win {
            let sem_target = target
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    if x.is_none() {
                        element_index.map(|i| format!("e{i}"))
                    } else {
                        None
                    }
                });

            if let Some(sem_t) = sem_target {
                let res = self
                    .semantic_act_internal(
                        &win.window_id,
                        &sem_t,
                        "type",
                        Some(text),
                        "left",
                        1,
                        clear_first,
                        press_enter,
                        stealth_focus,
                    )
                    .await;
                if res.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    let nx = res
                        .get("x")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32)
                        .unwrap_or(inner.virtual_cursor_norm.0);
                    let ny = res
                        .get("y")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32)
                        .unwrap_or(inner.virtual_cursor_norm.1);
                    inner.virtual_cursor_norm = (nx, ny);
                    let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
                    let short_txt = truncate_ellipsis(text, 14);
                    let app_lbl = if !win.app.is_empty() {
                        win.app.as_str()
                    } else {
                        "窗口"
                    };
                    self.emit_hud_for_window(
                        &format!("直注「{short_txt}」· {app_lbl}"),
                        "click",
                        Some("click"),
                        "AI · 输入",
                        Some(nx as f64),
                        Some(ny as f64),
                        Some(&win.window_id),
                        false,
                        Some(elapsed),
                        None,
                    )
                    .await;
                    return Ok(merge_json(
                        json!({
                            "ok": true,
                            "action": "type",
                            "silent": true,
                            "window_id": win.window_id,
                            "typed_length": text.chars().count(),
                            "press_enter": press_enter,
                            "elapsed_ms": elapsed,
                        }),
                        res,
                    ));
                }
                if x.is_none() || y.is_none() {
                    let err_msg = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("not found");
                    return Err(anyhow!("未找到输入控件 '{sem_t}': {err_msg}"));
                }
            }
        } else if let Some(sem_t) = target.map(str::trim).filter(|s| !s.is_empty()) {
            if x.is_none() || y.is_none() {
                return Err(anyhow!(
                    "当前未绑定目标窗口，无法按语义目标 '{sem_t}' 输入；请先调用 computer_bind_window 或传入 window_id"
                ));
            }
        }

        if let Some(idx) = element_index {
            if x.is_none() || y.is_none() {
                if inner.cached_elements.is_empty() {
                    if let Some(ref win) = target_win {
                        inner.cached_elements =
                            self.fetch_elements_unlocked(&win.window_id, 55).await;
                    }
                }
                if let Some(el) = inner.cached_elements.iter().find(|e| e.index == idx) {
                    x = Some(el.x as f64);
                    y = Some(el.y as f64);
                }
            }
        }

        // 2. Silent window typing
        if let Some(ref win) = target_win {
            if let (Some(px), Some(py)) = (x, y) {
                inner.virtual_cursor_norm = (
                    px.clamp(0.0, 1000.0).round() as i32,
                    py.clamp(0.0, 1000.0).round() as i32,
                );
            }
            let res = if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.type_text(text, x, y, clear_first, press_enter).await?
            } else {
                let wid_owned = win.window_id.clone();
                let text_owned = text.to_string();
                let fx = x.or(Some(inner.virtual_cursor_norm.0 as f64));
                let fy = y.or(Some(inner.virtual_cursor_norm.1 as f64));
                self.run_blocking(move |p| {
                    p.silent_type(
                        &wid_owned,
                        &text_owned,
                        if x.is_some() { fx } else { None },
                        if y.is_some() { fy } else { None },
                        clear_first,
                        press_enter,
                        stealth_focus,
                    )
                })
                .await??
            };
            if res.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                let err_msg = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("target window could not be activated");
                return Err(anyhow!("向窗口 {} 输入失败: {err_msg}", win.window_id));
            }
            let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
            let short_txt = truncate_ellipsis(text, 14);
            let app_lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("输入「{short_txt}」· {app_lbl}"),
                "click",
                Some(if x.is_some() && y.is_some() {
                    "click"
                } else {
                    "move"
                }),
                "AI · 输入",
                Some(inner.virtual_cursor_norm.0 as f64),
                Some(inner.virtual_cursor_norm.1 as f64),
                Some(&win.window_id),
                false,
                Some(elapsed),
                None,
            )
            .await;
            return Ok(merge_json(
                json!({
                    "ok": true,
                    "action": "type",
                    "silent": true,
                    "window_id": win.window_id,
                    "typed_length": text.chars().count(),
                    "press_enter": press_enter,
                    "elapsed_ms": elapsed,
                }),
                res,
            ));
        }

        // 3. Foreground desktop typing (never re-locks `sess.inner`!)
        let _fg = self.fg_lock.lock().await;
        let prev_fg = self.frontmost_native_window().await;
        if let (Some(px), Some(py)) = (x, y) {
            let (sx, sy) = self.norm_to_screen(px, py, monitor_index).await;
            self.run_blocking(move |p| p.fg_click(sx, sy, "left", 1))
                .await??;
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
        let text_owned = text.to_string();
        self.run_blocking(move |p| p.fg_type(&text_owned, clear_first, press_enter))
            .await??;
        let after_fg = if press_enter {
            tokio::time::sleep(Duration::from_millis(55)).await;
            self.frontmost_native_window().await
        } else {
            prev_fg.clone()
        };
        let window_changed = match (&prev_fg, &after_fg) {
            (Some(a), Some(b)) => a.window_id != b.window_id || a.title != b.title,
            (None, Some(_)) => true,
            _ => false,
        };
        let elapsed = round1(t0.elapsed().as_secs_f64() * 1000.0);
        Ok(json!({
            "ok": true,
            "action": "type",
            "silent": false,
            "typed_length": text.chars().count(),
            "press_enter": press_enter,
            "elapsed_ms": elapsed,
            "window_changed": window_changed,
            "active_window": after_fg.map(|w| json!({
                "window_id": w.window_id,
                "app": w.app,
                "title": w.title,
            })),
        }))
    }

    pub async fn press_key(
        &self,
        keys: &str,
        window_id: Option<&str>,
        session_id: Option<&str>,
        stealth_focus: bool,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        self.check_high_risk_action("key", keys)?;
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        if let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        {
            let res = if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.press_key(keys).await?
            } else {
                let wid_owned = win.window_id.clone();
                let keys_owned = keys.to_string();
                let (cx, cy) = (
                    inner.virtual_cursor_norm.0 as f64,
                    inner.virtual_cursor_norm.1 as f64,
                );
                self.run_blocking(move |p| {
                    p.silent_key(&wid_owned, &keys_owned, cx, cy, stealth_focus)
                })
                .await??
            };
            let app_lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("按键 {keys} · {app_lbl}"),
                "work",
                None,
                "AI",
                None,
                None,
                Some(&win.window_id),
                false,
                None,
                None,
            )
            .await;
            let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
            if !ok {
                let err_msg = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("target window could not be activated");
                return Err(anyhow!(
                    "向窗口 {} 发送按键 {keys} 失败: {err_msg}",
                    win.window_id
                ));
            }
            let out_keys = res.get("keys").and_then(|v| v.as_str()).unwrap_or(keys);
            return Ok(json!({
                "ok": ok,
                "action": "key",
                "silent": true,
                "window_id": win.window_id,
                "keys": out_keys,
            }));
        }

        let _fg = self.fg_lock.lock().await;
        let prev_fg = self.frontmost_native_window().await;
        let keys_owned = keys.to_string();
        let res = self.run_blocking(move |p| p.fg_key(&keys_owned)).await??;
        tokio::time::sleep(Duration::from_millis(55)).await;
        let after_fg = self.frontmost_native_window().await;
        let window_changed = match (&prev_fg, &after_fg) {
            (Some(a), Some(b)) => a.window_id != b.window_id || a.title != b.title,
            (None, Some(_)) => true,
            _ => false,
        };
        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
        Ok(json!({
            "ok": ok,
            "action": "key",
            "silent": false,
            "keys": keys,
            "window_changed": window_changed,
            "active_window": after_fg.map(|w| json!({
                "window_id": w.window_id,
                "app": w.app,
                "title": w.title,
            })),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn scroll(
        &self,
        direction: &str,
        ticks: i32,
        x: Option<f64>,
        y: Option<f64>,
        monitor_index: u32,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let t = ticks.clamp(1, 30);
        let d = direction.trim().to_ascii_lowercase();
        let dir = match d.as_str() {
            "up" | "down" | "left" | "right" => d.as_str(),
            _ => "down",
        };

        if let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        {
            let sx_norm = x.unwrap_or(inner.virtual_cursor_norm.0 as f64).clamp(0.0, 1000.0);
            let sy_norm = y.unwrap_or(inner.virtual_cursor_norm.1 as f64).clamp(0.0, 1000.0);
            if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.scroll(dir, t, sx_norm, sy_norm).await?;
            } else {
                let wid_owned = win.window_id.clone();
                let dir_owned = dir.to_string();
                self.run_blocking(move |p| {
                    p.silent_scroll(&wid_owned, &dir_owned, t, sx_norm, sy_norm)
                })
                .await??;
            }
            inner.virtual_cursor_norm = (sx_norm.round() as i32, sy_norm.round() as i32);
            let dir_cn = match dir {
                "up" => "向上滚动",
                "left" => "向左滚动",
                "right" => "向右滚动",
                _ => "向下滚动",
            };
            let app_lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("{dir_cn} · {app_lbl}"),
                "work",
                Some("scroll"),
                &format!("AI · {}", dir_cn.chars().take(2).collect::<String>()),
                Some(sx_norm),
                Some(sy_norm),
                Some(&win.window_id),
                false,
                None,
                None,
            )
            .await;
            return Ok(json!({
                "ok": true,
                "action": "scroll",
                "silent": true,
                "window_id": win.window_id,
                "direction": dir,
                "ticks": t,
            }));
        }

        let _fg = self.fg_lock.lock().await;
        let (sx, sy) = match (x, y) {
            (Some(px), Some(py)) => self.norm_to_screen(px, py, monitor_index).await,
            _ => {
                let (cx, cy) = self.run_blocking(|p| p.cursor_pos()).await.unwrap_or((500, 500));
                (cx as f64, cy as f64)
            }
        };
        let dir_owned = dir.to_string();
        self.run_blocking(move |p| p.fg_scroll(sx, sy, &dir_owned, t))
            .await??;
        Ok(json!({
            "ok": true,
            "action": "scroll",
            "silent": false,
            "direction": dir,
            "ticks": t,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn drag(
        &self,
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
        monitor_index: u32,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let sess = self.get_or_create_session(session_id);
        let mut inner = sess.inner.lock().await;
        inner.last_used_ts = now_unix_secs();

        let ex = end_x.clamp(0.0, 1000.0).round() as i32;
        let ey = end_y.clamp(0.0, 1000.0).round() as i32;

        if let Some(win) = self
            .resolve_active_silent_window(window_id, &mut inner)
            .await
        {
            if let Some(cdp) = self.get_cdp(&win.window_id) {
                cdp.drag(start_x, start_y, end_x, end_y).await?;
            } else {
                let wid_owned = win.window_id.clone();
                self.run_blocking(move |p| {
                    p.silent_drag(&wid_owned, start_x, start_y, end_x, end_y)
                })
                .await??;
            }
            inner.virtual_cursor_norm = (ex, ey);
            inner.last_marker = Some((ex, ey, "drag".into(), now_unix_secs()));
            let app_lbl = if !win.app.is_empty() {
                win.app.as_str()
            } else {
                "窗口"
            };
            self.emit_hud_for_window(
                &format!("拖拽元素 · {app_lbl}"),
                "click",
                Some("click"),
                "AI · 拖拽",
                Some(ex as f64),
                Some(ey as f64),
                Some(&win.window_id),
                false,
                None,
                None,
            )
            .await;
            return Ok(json!({
                "ok": true,
                "action": "drag",
                "silent": true,
                "window_id": win.window_id,
                "end_x": ex,
                "end_y": ey,
            }));
        }

        let _fg = self.fg_lock.lock().await;
        let (sx1, sy1) = self.norm_to_screen(start_x, start_y, monitor_index).await;
        let (sx2, sy2) = self.norm_to_screen(end_x, end_y, monitor_index).await;
        self.run_blocking(move |p| p.fg_drag(sx1, sy1, sx2, sy2))
            .await??;
        inner.last_marker = Some((ex, ey, "drag".into(), now_unix_secs()));
        Ok(json!({
            "ok": true,
            "action": "drag",
            "silent": false,
            "end_x": ex,
            "end_y": ey,
        }))
    }

    // ------------------------------------------------------------------
    // Text Wait, User Auth Handoff & Click-Through Guide Annotations
    // ------------------------------------------------------------------
    pub async fn wait_for_text(
        &self,
        query: &str,
        timeout_ms: f64,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let eff_wid = match window_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(w) => w.to_string(),
            None => self.bound_window_id(session_id).await.unwrap_or_default(),
        };
        if eff_wid.is_empty() {
            return Ok(json!({ "ok": false, "found": false, "error": "No bound window" }));
        }
        if let Some(cdp) = self.get_cdp(&eff_wid) {
            return Ok(cdp.wait_for_text(query, timeout_ms).await);
        }

        let t0 = Instant::now();
        let clamped_ms = timeout_ms.clamp(50.0, 15_000.0);
        let deadline = t0 + Duration::from_secs_f64(clamped_ms / 1000.0);
        let ql = query.trim().to_lowercase();

        while Instant::now() < deadline {
            self.check_not_stopped()?;
            let snap = self.snapshot_ui_internal(&eff_wid, 65, true).await;
            if let Some(elems) = snap.get("elements").and_then(|v| v.as_array()) {
                for e in elems {
                    let name = e
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    let val = e
                        .get("value")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if name.contains(&ql) || val.contains(&ql) {
                        return Ok(json!({
                            "ok": true,
                            "found": true,
                            "element": e,
                            "elapsed_ms": round1(t0.elapsed().as_secs_f64() * 1000.0),
                        }));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        Ok(json!({
            "ok": true,
            "found": false,
            "elapsed_ms": round1(t0.elapsed().as_secs_f64() * 1000.0),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn wait_for_user_auth(
        &self,
        reason: &str,
        title: &str,
        auto_pop_window: bool,
        timeout_sec: f64,
        window_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.check_not_stopped()?;
        let req_ts = now_unix_secs();
        let sess = self.get_or_create_session(session_id);

        let (wid, meta, initial_gate) = {
            let inner = sess.inner.lock().await;
            let wid = window_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| inner.bound_window_id.clone())
                .unwrap_or_default();
            let meta = self.get_hud_metadata(if wid.is_empty() { None } else { Some(&wid) }).await;
            let initial_gate = if wid.is_empty() {
                AuthGate::default()
            } else {
                self.detect_auth_gate_internal(Some(&wid)).await
            };
            let eff_title = if !title.trim().is_empty() {
                title.trim().to_string()
            } else if !initial_gate.title.is_empty() {
                initial_gate.title.clone()
            } else {
                "需要你完成登录 / 授权".to_string()
            };
            let eff_reason = if !reason.trim().is_empty() {
                reason.trim().to_string()
            } else if !initial_gate.reason.is_empty() {
                initial_gate.reason.clone()
            } else {
                "完成后点灵动岛「我已完成」自动切回后台继续".to_string()
            };
            if !wid.is_empty() && auto_pop_window && !cfg!(target_os = "macos") {
                let _ = self.set_window_visibility_internal(&wid, true).await;
            }
            self.hud
                .notify_auth(&eff_title, &eff_reason, auto_pop_window, Some(&meta));
            (wid, meta, initial_gate)
        };

        let had_initial_gate = initial_gate.needed;
        let mut clear_streak: u32 = 0;
        let mut last_probe_ts = now_unix_secs();
        let deadline = req_ts + timeout_sec.clamp(5.0, 600.0);

        while now_unix_secs() < deadline {
            self.check_not_stopped()?;
            if self.hud.check_auth_resolved(req_ts) {
                if !wid.is_empty() && !cfg!(target_os = "macos") {
                    let _ = self.set_window_visibility_internal(&wid, false).await;
                }
                {
                    let mut inner = sess.inner.lock().await;
                    inner.watching_window = false;
                }
                return Ok(json!({
                    "ok": true,
                    "resolved": true,
                    "resolved_by": "dynamic_island_button",
                    "window_id": if wid.is_empty() { None } else { Some(wid) },
                    "elapsed_sec": round1(now_unix_secs() - req_ts),
                }));
            }

            let now = now_unix_secs();
            if !wid.is_empty() && had_initial_gate && (now - last_probe_ts >= 1.0) {
                last_probe_ts = now;
                let gate_now = self.detect_auth_gate_internal(Some(&wid)).await;
                if !gate_now.needed {
                    clear_streak += 1;
                    if clear_streak >= 2 {
                        self.hud.notify_auth_done(
                            "✓ 检测到扫码 / 登录成功 · 已自动切回后台继续！",
                            Some(&meta),
                        );
                        if !cfg!(target_os = "macos") {
                            let _ = self.set_window_visibility_internal(&wid, false).await;
                        }
                        {
                            let mut inner = sess.inner.lock().await;
                            inner.watching_window = false;
                        }
                        return Ok(json!({
                            "ok": true,
                            "resolved": true,
                            "resolved_by": "auto_detected_login_success",
                            "window_id": wid,
                            "url": gate_now.url,
                            "elapsed_sec": round1(now - req_ts),
                        }));
                    }
                } else {
                    clear_streak = 0;
                }
            }
            tokio::time::sleep(Duration::from_millis(180)).await;
        }

        Ok(json!({
            "ok": false,
            "resolved": false,
            "timeout": true,
            "window_id": if wid.is_empty() { None } else { Some(wid) },
            "message": "等待登录/授权超时。",
        }))
    }

    pub async fn annotate(
        &self,
        items: Vec<Value>,
        window_id: Option<&str>,
        session_id: Option<&str>,
        duration_sec: f64,
        banner: &str,
    ) -> Result<Value> {
        let eff_wid = match window_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(w) => Some(w.to_string()),
            None => self.bound_window_id(session_id).await,
        };
        let meta = self.get_hud_metadata(eff_wid.as_deref()).await;
        let mut cleaned: Vec<Value> = Vec::with_capacity(items.len().min(12));

        for (idx, it) in items.into_iter().take(12).enumerate() {
            let Some(obj) = it.as_object() else {
                continue;
            };
            let id = obj
                .get("id")
                .or_else(|| obj.get("step"))
                .and_then(|v| v.as_u64())
                .unwrap_or((idx + 1) as u64);

            // Accept either {x, y, w, h} or {x1, y1, x2, y2}
            let (x, y, w, h) = if obj.contains_key("x1") || obj.contains_key("x2") {
                let x1 = obj.get("x1").and_then(|v| v.as_f64()).unwrap_or(500.0);
                let y1 = obj.get("y1").and_then(|v| v.as_f64()).unwrap_or(500.0);
                let x2 = obj.get("x2").and_then(|v| v.as_f64()).unwrap_or(x1);
                let y2 = obj.get("y2").and_then(|v| v.as_f64()).unwrap_or(y1);
                if x2 > x1 && y2 > y1 {
                    ((x1 + x2) * 0.5, (y1 + y2) * 0.5, x2 - x1, y2 - y1)
                } else {
                    (x1, y1, 0.0, 0.0)
                }
            } else {
                let px = obj.get("x").and_then(|v| v.as_f64()).unwrap_or(500.0);
                let py = obj.get("y").and_then(|v| v.as_f64()).unwrap_or(500.0);
                let pw = obj.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let ph = obj.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
                (px, py, pw, ph)
            };

            let label: String = obj
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(36).collect())
                .unwrap_or_else(|| format!("#{id}"));
            let color = obj
                .get("color")
                .and_then(|v| v.as_str())
                .unwrap_or("cyan");
            let kind = obj
                .get("kind")
                .or_else(|| obj.get("style"))
                .and_then(|v| v.as_str())
                .unwrap_or(if w > 0.0 { "box" } else { "ring" });

            cleaned.push(json!({
                "id": id,
                "x": x,
                "y": y,
                "w": w,
                "h": h,
                "label": label,
                "color": color,
                "kind": kind,
            }));
        }

        let text = if banner.trim().is_empty() {
            format!("屏幕指引标注 · {} 处目标", cleaned.len())
        } else {
            banner.trim().to_string()
        };
        self.hud
            .notify_annotate_raw(&cleaned, duration_sec, &text, Some(&meta));
        Ok(json!({
            "ok": true,
            "annotated_count": cleaned.len(),
            "duration_sec": duration_sec,
        }))
    }

    pub async fn clear_annotations(&self) -> Result<Value> {
        self.hud.notify_clear_annotations();
        Ok(json!({ "ok": true }))
    }

    // ------------------------------------------------------------------
    // High-Speed Batch + FlashCUA Compact RIL Script Runner
    // ------------------------------------------------------------------
    pub async fn execute_batch(
        &self,
        actions: Vec<Value>,
        monitor_index: u32,
        window_id: Option<&str>,
        session_id: Option<&str>,
        inter_action_delay_ms: u64,
    ) -> Result<Value> {
        if actions.is_empty() {
            return Ok(json!({ "ok": false, "error": "actions list cannot be empty" }));
        }
        let sid = Self::normalize_session_id(session_id);
        let t0 = Instant::now();
        let total = actions.len().min(20);
        let mut results: Vec<Value> = Vec::with_capacity(total);

        for (idx_zero, step) in actions.into_iter().take(20).enumerate() {
            self.check_not_stopped()?;
            let idx = idx_zero + 1;
            let Some(obj) = step.as_object() else {
                continue;
            };
            let act = obj
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let step_wid = obj
                .get("window_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(window_id);
            let stealth = obj
                .get("stealth_focus")
                .or_else(|| obj.get("stealth"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let mut r = match act.as_str() {
                "click" | "dclick" | "rclick" => {
                    let btn = if act == "rclick" {
                        "right"
                    } else {
                        obj.get("button").and_then(|v| v.as_str()).unwrap_or("left")
                    };
                    let clks = if act == "dclick" {
                        2
                    } else {
                        obj.get("clicks").and_then(|v| v.as_u64()).unwrap_or(1) as u32
                    };
                    self.click(
                        obj.get("x").and_then(|v| v.as_f64()),
                        obj.get("y").and_then(|v| v.as_f64()),
                        btn,
                        clks,
                        monitor_index,
                        step_wid,
                        obj.get("element_index")
                            .and_then(|v| v.as_u64())
                            .map(|v| v as usize),
                        obj.get("target").and_then(|v| v.as_str()),
                        Some(&sid),
                        stealth,
                    )
                    .await?
                }
                "type" | "fill" => {
                    self.type_text(
                        obj.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                        obj.get("x").and_then(|v| v.as_f64()),
                        obj.get("y").and_then(|v| v.as_f64()),
                        obj.get("clear_first")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        obj.get("press_enter")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        monitor_index,
                        step_wid,
                        obj.get("element_index")
                            .and_then(|v| v.as_u64())
                            .map(|v| v as usize),
                        obj.get("target").and_then(|v| v.as_str()),
                        Some(&sid),
                        stealth,
                    )
                    .await?
                }
                "key" => {
                    self.press_key(
                        obj.get("keys").and_then(|v| v.as_str()).unwrap_or(""),
                        step_wid,
                        Some(&sid),
                        stealth,
                    )
                    .await?
                }
                "scroll" => {
                    self.scroll(
                        obj.get("direction")
                            .and_then(|v| v.as_str())
                            .unwrap_or("down"),
                        obj.get("ticks").and_then(|v| v.as_i64()).unwrap_or(5) as i32,
                        obj.get("x").and_then(|v| v.as_f64()),
                        obj.get("y").and_then(|v| v.as_f64()),
                        monitor_index,
                        step_wid,
                        Some(&sid),
                    )
                    .await?
                }
                "move" => {
                    self.move_cursor(
                        obj.get("x").and_then(|v| v.as_f64()).unwrap_or(500.0),
                        obj.get("y").and_then(|v| v.as_f64()).unwrap_or(500.0),
                        monitor_index,
                        step_wid,
                        Some(&sid),
                    )
                    .await?
                }
                "drag" => {
                    self.drag(
                        obj.get("start_x").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        obj.get("start_y").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        obj.get("end_x").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        obj.get("end_y").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        monitor_index,
                        step_wid,
                        Some(&sid),
                    )
                    .await?
                }
                "open" => {
                    self.open_target(
                        obj.get("target").and_then(|v| v.as_str()).unwrap_or(""),
                        obj.get("silent").and_then(|v| v.as_bool()),
                        obj.get("watch").and_then(|v| v.as_bool()),
                        Some(&sid),
                        obj.get("new_lane")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        obj.get("isolated_profile")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    )
                    .await?
                }
                "bind" => {
                    self.bind_window(obj.get("target").and_then(|v| v.as_str()), Some(&sid))
                        .await?
                }
                "wait_for" => {
                    let q = obj
                        .get("text")
                        .or_else(|| obj.get("target"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let timeout_ms = obj
                        .get("timeout_ms")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(2500.0);
                    self.wait_for_text(q, timeout_ms, step_wid, Some(&sid))
                        .await?
                }
                "wait_change" => {
                    let timeout_ms = obj
                        .get("timeout_ms")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(350.0);
                    let base = self
                        .change_baseline(step_wid, Some(&sid), monitor_index)
                        .await;
                    let cr = self
                        .smart_settle(&base, step_wid, Some(&sid), monitor_index, timeout_ms)
                        .await;
                    serde_json::to_value(cr).unwrap_or_else(|_| json!({ "changed": false }))
                }
                "annotate" => {
                    self.annotate(vec![step.clone()], step_wid, Some(&sid), 6.0, "")
                        .await?
                }
                "clear_annotations" => self.clear_annotations().await?,
                "wait" => {
                    let secs = obj
                        .get("seconds")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.15)
                        .clamp(0.01, 8.0);
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    json!({ "ok": true, "action": "wait", "seconds": secs })
                }
                other => json!({
                    "ok": false,
                    "action": other,
                    "error": format!("Unsupported batch action: {other}"),
                }),
            };

            if let Some(m) = r.as_object_mut() {
                m.insert("step".into(), json!(idx));
                m.insert("total".into(), json!(total));
            }
            results.push(r);

            let watching = self.hud.is_watching(false);
            let step_delay = if watching {
                inter_action_delay_ms.max(160)
            } else {
                inter_action_delay_ms
            };
            if idx < total
                && step_delay > 0
                && !matches!(act.as_str(), "wait" | "wait_for" | "wait_change")
            {
                tokio::time::sleep(Duration::from_millis(step_delay)).await;
            }
        }

        let elapsed_ms = round1(t0.elapsed().as_secs_f64() * 1000.0);
        let eff_wid = match window_id {
            Some(w) => Some(w.to_string()),
            None => self.bound_window_id(Some(&sid)).await,
        };
        self.emit_hud_for_window(
            &format!("✓ 连招完成 ({}步)", results.len()),
            "done",
            None,
            "AI",
            None,
            None,
            eff_wid.as_deref(),
            true,
            Some(elapsed_ms),
            None,
        )
        .await;

        Ok(json!({
            "ok": true,
            "executed_count": results.len(),
            "elapsed_ms": elapsed_ms,
            "results": results,
        }))
    }

    pub async fn run_script(
        &self,
        script: &str,
        window_id: Option<&str>,
        session_id: Option<&str>,
        monitor_index: u32,
    ) -> Result<Value> {
        let parsed: Vec<RilAction> = parse_ril_script(script);
        if parsed.is_empty() {
            return Ok(json!({
                "ok": false,
                "error": format!("No valid RIL commands parsed from script: {script:?}"),
            }));
        }
        let actions: Vec<Value> = parsed
            .into_iter()
            .filter_map(|a| serde_json::to_value(a).ok())
            .collect();
        self.execute_batch(actions, monitor_index, window_id, session_id, 15)
            .await
    }

    // ------------------------------------------------------------------
    // TRUE 10-WAY PARALLEL ORCHESTRATOR (`execute_parallel` with JoinSet)
    // ------------------------------------------------------------------
    pub async fn execute_parallel(
        self: &Arc<Self>,
        tasks: Vec<Value>,
        max_concurrency: usize,
        default_observe: &str,
    ) -> Result<Value> {
        if tasks.is_empty() {
            return Ok(json!({ "ok": false, "error": "tasks list cannot be empty" }));
        }

        let capped: Vec<Value> = tasks.into_iter().take(12).collect();
        let total = capped.len();
        let workers = max_concurrency.clamp(1, 12).min(total);
        let t0 = Instant::now();

        struct LanesResetGuard<'a>(&'a AtomicUsize);
        impl Drop for LanesResetGuard<'_> {
            fn drop(&mut self) {
                self.0.store(0, Ordering::SeqCst);
            }
        }
        self.active_parallel_lanes.store(total, Ordering::SeqCst);
        let _lanes_guard = LanesResetGuard(&self.active_parallel_lanes);

        self.hud.notify_status(
            &format!("⚡ {total}路并行启动中..."),
            "work",
            None,
            false,
            None,
            None,
            total,
        );

        let sem = Arc::new(Semaphore::new(workers));
        let completed = Arc::new(AtomicUsize::new(0));
        let default_obs = default_observe.trim().to_ascii_lowercase();
        let mut join_set: JoinSet<(usize, Value)> = JoinSet::new();

        for (pos, task) in capped.into_iter().enumerate() {
            let engine = Arc::clone(self);
            let permit_sem = Arc::clone(&sem);
            let done_counter = Arc::clone(&completed);
            let def_obs = default_obs.clone();

            join_set.spawn(async move {
                let _permit = permit_sem.acquire_owned().await;
                let lane_idx = pos + 1;
                let lt0 = Instant::now();
                let obj = task.as_object();
                let sid = obj
                    .and_then(|m| m.get("session_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("lane-{lane_idx}"));
                let observe = obj
                    .and_then(|m| m.get("observe"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(def_obs);

                let mut out = serde_json::Map::new();
                out.insert("lane".into(), json!(lane_idx));
                out.insert("session_id".into(), json!(sid));
                out.insert("ok".into(), json!(true));

                let lane_res: Result<()> = async {
                    engine.check_not_stopped()?;

                    if let Some(open_target_str) = obj
                        .and_then(|m| m.get("open"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        let isolated = obj
                            .and_then(|m| m.get("isolated_profile"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let r_open = engine
                            .open_target(
                                open_target_str,
                                Some(true),
                                Some(false),
                                Some(&sid),
                                true,
                                isolated,
                            )
                            .await?;
                        if let Some(t) = r_open.get("target") {
                            out.insert("opened".into(), t.clone());
                        }
                        if let Some(w) = r_open.get("window_id") {
                            out.insert("window_id".into(), w.clone());
                        }
                        if let Some(gate) = r_open.get("auth_gate").filter(|v| !v.is_null()) {
                            out.insert("auth_gate".into(), gate.clone());
                        }
                        if let Some(wid) = r_open.get("window_id").and_then(|v| v.as_str()) {
                            if wid.starts_with("cdp-") {
                                let base = engine.change_baseline(Some(wid), Some(&sid), 1).await;
                                let _ = engine
                                    .smart_settle(&base, Some(wid), Some(&sid), 1, 450.0)
                                    .await;
                            }
                        }
                    } else if let Some(bind_q) = obj
                        .and_then(|m| m.get("bind"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        let r_bind = engine.bind_window(Some(bind_q), Some(&sid)).await?;
                        if r_bind.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            let err = r_bind
                                .get("error")
                                .and_then(|v| v.as_str())
                                .unwrap_or("bind failed");
                            return Err(anyhow!("{err}"));
                        }
                        if let Some(w) = r_bind.get("bound_window_id") {
                            out.insert("window_id".into(), w.clone());
                        }
                    } else if let Some(wid_str) = obj
                        .and_then(|m| m.get("window_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        let _ = engine.bind_window(Some(wid_str), Some(&sid)).await?;
                        out.insert("window_id".into(), json!(wid_str));
                    }

                    if let Some(script_str) = obj
                        .and_then(|m| m.get("script"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        let r_run = engine.run_script(script_str, None, Some(&sid), 1).await?;
                        out.insert(
                            "run".into(),
                            json!({
                                "ok": r_run.get("ok"),
                                "count": r_run.get("executed_count"),
                                "ms": r_run.get("elapsed_ms"),
                            }),
                        );
                    } else if let Some(acts) = obj
                        .and_then(|m| m.get("actions"))
                        .and_then(|v| v.as_array())
                        .filter(|a| !a.is_empty())
                    {
                        let r_batch = engine
                            .execute_batch(acts.clone(), 1, None, Some(&sid), 15)
                            .await?;
                        out.insert(
                            "run".into(),
                            json!({
                                "ok": r_batch.get("ok"),
                                "count": r_batch.get("executed_count"),
                                "ms": r_batch.get("elapsed_ms"),
                            }),
                        );
                    }

                    let eff_wid = out
                        .get("window_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| None);
                    let eff_wid = match eff_wid {
                        Some(w) => Some(w),
                        None => engine.bound_window_id(Some(&sid)).await,
                    };
                    if let Some(ref w) = eff_wid {
                        out.insert("window_id".into(), json!(w));
                    }

                    if let Some(ref wid) = eff_wid {
                        if observe == "ax" {
                            let snap = engine.snapshot(Some(wid), Some(&sid), 30, false).await?;
                            let compact: Vec<String> = snap
                                .get("elements")
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .take(18)
                                        .map(|e| {
                                            format!(
                                                "[{}]{}:'{}'@({},{})",
                                                e.get("ref").and_then(|v| v.as_str()).unwrap_or("?"),
                                                e.get("role")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("el"),
                                                e.get("name")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or(""),
                                                e.get("x").and_then(|v| v.as_i64()).unwrap_or(0),
                                                e.get("y").and_then(|v| v.as_i64()).unwrap_or(0),
                                            )
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            out.insert(
                                "snapshot".into(),
                                json!({
                                    "title": snap.get("window_title").or_else(|| snap.get("title")).and_then(|v| v.as_str()).unwrap_or(""),
                                    "url": snap.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                                    "backend": snap.get("backend").and_then(|v| v.as_str()).unwrap_or(""),
                                    "count": snap.get("count").and_then(|v| v.as_u64()).unwrap_or(0),
                                    "elements": compact,
                                }),
                            );
                        } else if observe == "image" {
                            let draw_grid = obj
                                .and_then(|m| m.get("draw_grid"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let max_dim = obj
                                .and_then(|m| m.get("max_dim"))
                                .and_then(|v| v.as_u64())
                                .map(|v| v as u32)
                                .unwrap_or(960);
                            let shot = engine
                                .screenshot(
                                    1,
                                    draw_grid,
                                    false,
                                    Some(wid),
                                    false,
                                    Some(&sid),
                                    None,
                                    false,
                                    Some(max_dim),
                                    Some(68),
                                )
                                .await?;
                            out.insert("image_b64".into(), json!(shot.jpeg_base64));
                            out.insert(
                                "image_size".into(),
                                json!(format!("{}x{}", shot.image_width, shot.image_height)),
                            );
                            out.insert("capture_ms".into(), json!(shot.capture_ms));
                        }
                    }
                    Ok(())
                }
                .await;

                if let Err(err) = lane_res {
                    out.insert("ok".into(), json!(false));
                    out.insert("error".into(), json!(err.to_string()));
                }

                let lane_ms = round1(lt0.elapsed().as_secs_f64() * 1000.0);
                out.insert("elapsed_ms".into(), json!(lane_ms));

                let done_now = done_counter.fetch_add(1, Ordering::SeqCst) + 1;
                engine.hud.notify_status(
                    &format!("⚡ {total}路并行 · 已完成 {done_now}/{total}"),
                    "work",
                    None,
                    false,
                    None,
                    Some(lane_ms),
                    total,
                );

                (pos, Value::Object(out))
            });
        }

        let mut ordered: Vec<Option<Value>> = vec![None; total];
        while let Some(joined) = join_set.join_next().await {
            if let Ok((pos, val)) = joined {
                if pos < ordered.len() {
                    ordered[pos] = Some(val);
                }
            }
        }

        drop(_lanes_guard);

        let wall_ms = round1(t0.elapsed().as_secs_f64() * 1000.0);
        let final_results: Vec<Value> = ordered.into_iter().flatten().collect();
        let ok_count = final_results
            .iter()
            .filter(|r| r.get("ok").and_then(|v| v.as_bool()) == Some(true))
            .count();

        self.hud.notify_status(
            &format!("✓ {total}路并行完成 ({ok_count}/{total})"),
            "done",
            None,
            true,
            None,
            Some(wall_ms),
            0,
        );

        Ok(json!({
            "ok": ok_count > 0,
            "total_lanes": total,
            "succeeded": ok_count,
            "wall_elapsed_ms": wall_ms,
            "amortized_ms_per_lane": round1(wall_ms / (total.max(1) as f64)),
            "results": final_results,
        }))
    }

    // ------------------------------------------------------------------
    // CDP Multi-Tab Management (`list_cdp_tabs`, `switch_cdp_tab`, `close_cdp_tab`)
    // ------------------------------------------------------------------
    fn active_cdp_port(&self, window_id: Option<&str>) -> Option<u16> {
        if let Some(wid) = window_id {
            if let Some(cdp) = self.get_cdp(wid) {
                return Some(cdp.port());
            }
        }
        self.cdp_port.read().ok().and_then(|g| *g)
    }

    pub async fn list_cdp_tabs(&self, window_id: Option<&str>) -> Vec<Value> {
        let Some(port) = self.active_cdp_port(window_id) else {
            return Vec::new();
        };
        let Ok(pages) = CdpSession::list_targets(port, Duration::from_secs(2)).await else {
            return Vec::new();
        };
        pages
            .into_iter()
            .enumerate()
            .map(|(idx, p)| {
                let tid_short: String = p.id.chars().take(8).collect();
                json!({
                    "index": idx + 1,
                    "target_id": p.id,
                    "title": p.title,
                    "url": p.url,
                    "window_id": format!("cdp-{port}-{tid_short}"),
                })
            })
            .collect()
    }

    pub async fn switch_cdp_tab(
        &self,
        window_id: Option<&str>,
        query_or_index: &str,
        session_id: Option<&str>,
    ) -> Result<Value> {
        let tabs = self.list_cdp_tabs(window_id).await;
        if tabs.is_empty() {
            return Ok(json!({ "ok": false, "error": "No open silent browser tabs" }));
        }
        let q = query_or_index.trim();
        let target_tab = if let Ok(num) = q.parse::<usize>() {
            if num >= 1 && num <= tabs.len() {
                Some(tabs[num - 1].clone())
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            let ql = q.to_lowercase();
            tabs.into_iter().find(|t| {
                t.get("target_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&ql)
                    || t.get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&ql)
                    || t.get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&ql)
            })
        });

        let Some(tab) = target_tab else {
            return Ok(json!({ "ok": false, "error": format!("No tab matching: {q}") }));
        };
        let Some(port) = self.active_cdp_port(window_id) else {
            return Ok(json!({ "ok": false, "error": "No active CDP port" }));
        };
        let tid = tab
            .get("target_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let _ = CdpSession::activate_target(port, &tid, Duration::from_secs(2)).await;

        let pages = CdpSession::list_targets(port, Duration::from_secs(2))
            .await
            .unwrap_or_default();
        let ws_url = pages
            .into_iter()
            .find(|p| p.id == tid)
            .map(|p| p.web_socket_debugger_url);

        let cdp_sess = Arc::new(CdpSession::new(port, Some(tid), ws_url));
        let _ = cdp_sess.wait_until_ready(Duration::from_secs(2)).await;

        let wid_key = tab
            .get("window_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        {
            let mut map = self.cdp_sessions.write().unwrap();
            map.insert(wid_key.clone(), cdp_sess);
        }
        let pid = self.cdp_browser_pid.load(Ordering::Relaxed);
        if pid > 0 {
            let mut pids = self.cdp_pids.write().unwrap();
            pids.insert(wid_key.clone(), pid);
        }
        if session_id.is_some() {
            let sess = self.get_or_create_session(session_id);
            let mut inner = sess.inner.lock().await;
            inner.bound_window_id = Some(wid_key.clone());
        }
        Ok(json!({
            "ok": true,
            "window_id": wid_key,
            "tab": tab,
        }))
    }

    async fn close_lane_internal(&self, window_id: &str) -> bool {
        let wid = window_id.trim();
        let cdp = {
            let mut map = self.cdp_sessions.write().unwrap();
            map.remove(wid)
        };
        if let Ok(mut pids) = self.cdp_pids.write() {
            pids.remove(wid);
        }
        if let Ok(mut meta) = self.hud_meta_cache.write() {
            meta.remove(wid);
        }
        if let Some(cdp_sess) = cdp {
            let tid = cdp_sess.target_id();
            let port = cdp_sess.port();
            cdp_sess.close().await;
            if let Some(tid) = tid {
                return CdpSession::close_target(port, &tid, Duration::from_secs(2))
                    .await
                    .unwrap_or(false);
            }
            return true;
        }
        false
    }

    pub async fn close_cdp_tab(&self, window_id: &str) -> Result<Value> {
        let ok = self.close_lane_internal(window_id).await;
        Ok(json!({
            "ok": ok,
            "closed_window_id": window_id,
        }))
    }

    // ------------------------------------------------------------------
    // Diagnostics
    // ------------------------------------------------------------------
    pub async fn get_system_diagnostics(&self) -> Value {
        let monitors = self.list_monitors_internal().await;
        let cursor = self.cursor_norm_desktop(1).await;
        let perms = self
            .run_blocking(|p| p.permissions_status())
            .await
            .unwrap_or_else(|_| json!({}));
        let session = self.get_session_state(None).await;
        let parallel_sessions = self.list_sessions().await;
        let windows_count = self.fetch_all_windows().await.len();

        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "edition": "Pure Rust Skydive Millisecond Kernel + 10-Way Parallel",
            "runtime": "pure_rust_native",
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "backend": self.platform.name(),
            "permissions": perms,
            "hud_enabled": self.hud.is_enabled(),
            "hud_port": self.hud.port(),
            "confirm_destructive": self.confirm_destructive(),
            "stopped": self.is_stopped(),
            "monitors": monitors,
            "cursor_norm": { "x": cursor.0, "y": cursor.1 },
            "session": session,
            "parallel_sessions": parallel_sessions,
            "windows_count": windows_count,
        })
    }
}

// ============================================================================
// Internal OS Spawn & Utility Helpers
// ============================================================================

fn spawn_os_target(
    target: &str,
    is_url: bool,
    watch: bool,
    browser_bin: Option<&str>,
    profile_dir: &Path,
    chromium_flags: &[String],
) -> Result<Option<u32>> {
    #[cfg(target_os = "macos")]
    {
        if is_url {
            if let Some(bin) = browser_bin {
                if !chromium_flags.is_empty() {
                    let app_name = if bin.contains("Google Chrome") {
                        Some("Google Chrome")
                    } else if bin.contains("Microsoft Edge") {
                        Some("Microsoft Edge")
                    } else if bin.contains("Brave Browser") {
                        Some("Brave Browser")
                    } else if bin.contains("Chromium") {
                        Some("Chromium")
                    } else {
                        None
                    };
                    if let Some(app) = app_name {
                        let _ = std::fs::create_dir_all(profile_dir);
                        let mut cmd = Command::new("open");
                        if !watch {
                            cmd.arg("-g");
                        }
                        cmd.args(["-na", app, "--args"]).args(chromium_flags);
                        cmd.stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        let _ = cmd.spawn().context("spawn macOS browser via open")?;
                        return Ok(None);
                    }
                }
            }
            let mut cmd = Command::new("open");
            if !watch {
                cmd.arg("-g");
            }
            cmd.arg(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = cmd.spawn().context("open macOS URL")?;
            return Ok(None);
        }

        let mut cmd = Command::new("open");
        if !watch {
            cmd.arg("-g");
        }
        if Path::new(target).exists() {
            cmd.arg(target);
        } else {
            cmd.args(["-a", target]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = cmd.spawn().context("open macOS application")?;
        Ok(None)
    }

    #[cfg(target_os = "windows")]
    {
        let _ = watch;
        if is_url {
            if let Some(bin) = browser_bin {
                if !chromium_flags.is_empty() {
                    let _ = std::fs::create_dir_all(profile_dir);
                    let child = Command::new(bin)
                        .args(chromium_flags)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("spawn Windows Chromium")?;
                    return Ok(Some(child.id()));
                }
            }
            let _ = Command::new("cmd")
                .args(["/C", "start", "", target])
                .spawn();
            return Ok(None);
        }
        match Command::new(target).spawn() {
            Ok(child) => Ok(Some(child.id())),
            Err(_) => {
                let _ = Command::new("cmd")
                    .args(["/C", "start", "", target])
                    .spawn();
                Ok(None)
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = watch;
        if is_url {
            if let Some(bin) = browser_bin {
                if !chromium_flags.is_empty() {
                    let _ = std::fs::create_dir_all(profile_dir);
                    let child = Command::new(bin)
                        .args(chromium_flags)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("spawn Linux browser")?;
                    return Ok(Some(child.id()));
                }
            }
            let _ = Command::new("xdg-open")
                .arg(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            return Ok(None);
        }
        let mut parts = target.split_whitespace();
        if let Some(prog) = parts.next() {
            let child = Command::new(prog)
                .args(parts)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("spawn Linux app")?;
            return Ok(Some(child.id()));
        }
        Ok(None)
    }
}

fn is_element_ref_token(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let no_at = trimmed.strip_prefix('@').unwrap_or(trimmed);
    let rest = no_at
        .strip_prefix('e')
        .or_else(|| no_at.strip_prefix('E'));
    match rest {
        Some(digits) => !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(2)).collect();
        format!("{head}…")
    }
}

fn merge_json(mut base: Value, extra: Value) -> Value {
    if let (Some(base_map), Some(extra_map)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_map {
            base_map.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    base
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

// ============================================================================
// Unit Tests (Mock PlatformBackend: 10-Way Concurrency, RIL, Stop, Guardrail)
// ============================================================================
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SemanticActResult, SnapshotResult};
    use std::sync::atomic::AtomicUsize;

    struct MockPlatform {
        windows: Vec<WindowInfo>,
        concurrent_now: AtomicUsize,
        concurrent_peak: AtomicUsize,
        capture_delay_ms: u64,
        clicks_recorded: StdMutex<Vec<(String, f64, f64)>>,
    }

    impl MockPlatform {
        fn new(n_windows: usize, capture_delay_ms: u64) -> Self {
            let windows = (1..=n_windows)
                .map(|i| WindowInfo {
                    window_id: format!("{}", 1000 + i),
                    pid: 500 + i as u32,
                    app: format!("App{i}"),
                    title: format!("Window {i}"),
                    left: 0,
                    top: 0,
                    width: 1200,
                    height: 800,
                    is_foreground: i == 1,
                    is_minimized: false,
                })
                .collect();
            Self {
                windows,
                concurrent_now: AtomicUsize::new(0),
                concurrent_peak: AtomicUsize::new(0),
                capture_delay_ms,
                clicks_recorded: StdMutex::new(Vec::new()),
            }
        }
    }

    impl PlatformBackend for MockPlatform {
        fn name(&self) -> &'static str {
            "mock"
        }
        fn list_windows(&self) -> Vec<WindowInfo> {
            self.windows.clone()
        }
        fn get_window(&self, window_id: &str) -> Option<WindowInfo> {
            self.windows
                .iter()
                .find(|w| w.window_id == window_id)
                .cloned()
        }
        fn set_visibility(&self, _window_id: &str, _watch: bool) -> bool {
            true
        }
        fn warm_stream(&self, _window_id: Option<&str>, _monitor: u32) -> bool {
            true
        }
        fn capture(&self, opts: &CaptureOptions) -> Result<CaptureResult> {
            let cur = self.concurrent_now.fetch_add(1, Ordering::SeqCst) + 1;
            self.concurrent_peak.fetch_max(cur, Ordering::SeqCst);
            if self.capture_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.capture_delay_ms));
            }
            self.concurrent_now.fetch_sub(1, Ordering::SeqCst);

            let hash = format!(
                "hash_{}",
                opts.window_id.as_deref().unwrap_or("desktop")
            );
            let unchanged = opts.if_changed_since_hash.as_deref() == Some(hash.as_str());
            Ok(CaptureResult {
                jpeg_base64: if unchanged {
                    String::new()
                } else {
                    "ZmFrZS1qcGVn".into()
                },
                image_width: 640,
                image_height: 400,
                logical_width: 1200,
                logical_height: 800,
                monitor_index: opts.monitor,
                cursor_norm_x: opts.cursor_x,
                cursor_norm_y: opts.cursor_y,
                timestamp: now_unix_secs(),
                execution_mode: "silent_window".into(),
                window_id: opts.window_id.clone(),
                window_title: "Mock Window".into(),
                auth_gate: None,
                frame_hash: hash,
                unchanged,
                capture_ms: 1.2,
                source: "mock_sck".into(),
                session_id: String::new(),
            })
        }
        fn frame_sig(&self, window_id: Option<&str>, _monitor: u32) -> Option<ChangeBaseline> {
            Some(ChangeBaseline {
                frame_hash: format!("sig_{}", window_id.unwrap_or("desktop")),
                tiles: vec![16; 144],
                timestamp: now_unix_secs(),
                ..Default::default()
            })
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
                changed: true,
                frame_hash: format!("{}_next", baseline.frame_hash),
                diff_pct: 12.5,
                elapsed_ms: 4.5,
                source: "mock_sck".into(),
                ..Default::default()
            }
        }
        fn ax_snapshot(
            &self,
            window_id: &str,
            _max_items: usize,
            _include_static_text: bool,
        ) -> SnapshotResult {
            let cur = self.concurrent_now.fetch_add(1, Ordering::SeqCst) + 1;
            self.concurrent_peak.fetch_max(cur, Ordering::SeqCst);
            if self.capture_delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.capture_delay_ms));
            }
            self.concurrent_now.fetch_sub(1, Ordering::SeqCst);
            SnapshotResult {
                ok: true,
                source: "mock_ax".into(),
                window_id: Some(window_id.into()),
                title: format!("Title {window_id}"),
                elements: vec![UiElementInfo {
                    index: 1,
                    ref_id: "e1".into(),
                    role: "button".into(),
                    name: "发送".into(),
                    x: 420,
                    y: 780,
                    width: 80,
                    height: 32,
                    source: "mock_ax".into(),
                    ..Default::default()
                }],
                elapsed_ms: 2.1,
                ..Default::default()
            }
        }
        fn ax_act(
            &self,
            _window_id: &str,
            ref_str: Option<&str>,
            query: Option<&str>,
            _role: Option<&str>,
            action: &str,
            _text: Option<&str>,
            _clear_first: bool,
            _press_enter: bool,
            _allow_stealth: bool,
        ) -> SemanticActResult {
            if ref_str == Some("@e1") || ref_str == Some("e1") || query == Some("发送") {
                SemanticActResult {
                    ok: true,
                    mode: "AXPress".into(),
                    action: action.into(),
                    matched_ref: Some("e1".into()),
                    matched_name: Some("发送".into()),
                    matched_role: Some("button".into()),
                    x: Some(420),
                    y: Some(780),
                    elapsed_ms: 1.5,
                    ..Default::default()
                }
            } else {
                SemanticActResult {
                    ok: false,
                    mode: "AX".into(),
                    action: action.into(),
                    error: Some("not found".into()),
                    ..Default::default()
                }
            }
        }
        fn silent_click(
            &self,
            window_id: &str,
            nx: f64,
            ny: f64,
            _button: &str,
            _clicks: u32,
            _stealth: bool,
        ) -> Result<Value> {
            self.clicks_recorded
                .lock()
                .unwrap()
                .push((window_id.to_string(), nx, ny));
            Ok(json!({ "ok": true, "mode": "mock_silent" }))
        }
        fn silent_move(&self, _window_id: &str, _nx: f64, _ny: f64) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn silent_scroll(
            &self,
            _window_id: &str,
            _direction: &str,
            _ticks: i32,
            _nx: f64,
            _ny: f64,
        ) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn silent_drag(
            &self,
            _window_id: &str,
            _sx: f64,
            _sy: f64,
            _ex: f64,
            _ey: f64,
        ) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn silent_key(
            &self,
            _window_id: &str,
            keys: &str,
            _nx: f64,
            _ny: f64,
            _stealth: bool,
        ) -> Result<Value> {
            Ok(json!({ "ok": true, "keys": keys }))
        }
        fn silent_type(
            &self,
            _window_id: &str,
            text: &str,
            _nx: Option<f64>,
            _ny: Option<f64>,
            _clear_first: bool,
            _press_enter: bool,
            _stealth: bool,
        ) -> Result<Value> {
            Ok(json!({ "ok": true, "typed_length": text.chars().count() }))
        }
        fn list_monitors(&self) -> Vec<MonitorGeometry> {
            vec![MonitorGeometry {
                index: 1,
                left: 0,
                top: 0,
                width: 2880,
                height: 1800,
                logical_left: 0.0,
                logical_top: 0.0,
                logical_width: 1440.0,
                logical_height: 900.0,
                scale_x: 2.0,
                scale_y: 2.0,
            }]
        }
        fn cursor_pos(&self) -> (i32, i32) {
            (720, 450)
        }
        fn fg_click(&self, _x: f64, _y: f64, _button: &str, _clicks: u32) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn fg_move(&self, _x: f64, _y: f64) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn fg_scroll(&self, _x: f64, _y: f64, _direction: &str, _ticks: i32) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn fg_drag(&self, _sx: f64, _sy: f64, _ex: f64, _ey: f64) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn fg_key(&self, _keys: &str) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn fg_type(&self, _text: &str, _clear_first: bool, _press_enter: bool) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        fn check_global_stop_hotkey(&self) -> bool {
            false
        }
        fn permissions_status(&self) -> Value {
            json!({ "sc_access": true, "ax_access": true })
        }
        fn run_hud_daemon(&self, _port: u16, _demo: bool) -> i32 {
            0
        }
    }

    fn make_engine(platform: Arc<MockPlatform>) -> Arc<DesktopEngine> {
        let tmp = std::env::temp_dir();
        let hud = Arc::new(HudBridge::with_config(
            47999,
            false,
            false,
            tmp.join("agy_engine_test_state.json"),
            tmp.join("agy_engine_test.pid"),
        ));
        Arc::new(DesktopEngine::with_config(platform, hud, 1280, 74))
    }

    #[tokio::test]
    async fn ten_way_parallel_executes_truly_concurrently() {
        let mock = Arc::new(MockPlatform::new(10, 40));
        let engine = make_engine(Arc::clone(&mock));

        let tasks: Vec<Value> = (1..=10)
            .map(|i| {
                json!({
                    "session_id": format!("lane-{i}"),
                    "bind": format!("{}", 1000 + i),
                    "script": "click @e1; scroll down 3",
                    "observe": "ax",
                })
            })
            .collect();

        let res = engine.execute_parallel(tasks, 10, "ax").await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["total_lanes"], 10);
        assert_eq!(res["succeeded"], 10);
        // With 10 lanes each sleeping 40ms in parallel, peak concurrency must exceed 1!
        assert!(
            mock.concurrent_peak.load(Ordering::SeqCst) >= 3,
            "expected true concurrent execution, got peak={}",
            mock.concurrent_peak.load(Ordering::SeqCst)
        );
        assert_eq!(engine.list_sessions().await.len(), 11); // default + 10 lanes

        let closed = engine.close_all_parallel_sessions().await.unwrap();
        assert_eq!(closed["closed_count"], 10);
        assert_eq!(engine.list_sessions().await.len(), 1);
    }

    #[tokio::test]
    async fn screenshot_if_changed_and_semantic_click_and_ril() {
        let mock = Arc::new(MockPlatform::new(2, 0));
        let engine = make_engine(Arc::clone(&mock));

        let b = engine.bind_window(Some("1001"), None).await.unwrap();
        assert_eq!(b["ok"], true);
        assert_eq!(engine.bound_window_id(None).await.as_deref(), Some("1001"));

        let s1 = engine
            .screenshot(1, true, true, None, false, None, None, false, None, None)
            .await
            .unwrap();
        assert!(!s1.unchanged);
        assert_eq!(s1.jpeg_base64, "ZmFrZS1qcGVn");

        let s2 = engine
            .screenshot(1, true, true, None, false, None, None, true, None, None)
            .await
            .unwrap();
        assert!(s2.unchanged);
        assert!(s2.jpeg_base64.is_empty());

        let ck = engine
            .click(None, None, "left", 1, 1, None, None, Some("发送"), None, false)
            .await
            .unwrap();
        assert_eq!(ck["ok"], true);
        assert_eq!(ck["x"], 420);
        assert_eq!(ck["y"], 780);

        let ril_res = engine
            .run_script("click 200,300; type 'hi' enter; key tab", None, None, 1)
            .await
            .unwrap();
        assert_eq!(ril_res["ok"], true);
        assert_eq!(ril_res["executed_count"], 3);
    }

    #[tokio::test]
    async fn emergency_stop_and_destructive_guardrail() {
        let mock = Arc::new(MockPlatform::new(1, 0));
        let engine = make_engine(mock);
        let _ = engine.bind_window(Some("1001"), None).await.unwrap();

        engine.trigger_emergency_stop("unit test stop");
        assert!(engine.is_stopped());
        let err = engine
            .click(Some(100.0), Some(100.0), "left", 1, 1, None, None, None, None, false)
            .await
            .unwrap_err();
        assert!(is_emergency_stop(&err));

        engine.reset_emergency_stop();
        assert!(!engine.is_stopped());

        // Destructive guardrail blocks cmd+q when enabled, allows when hook approves
        engine.set_confirm_destructive(true);
        assert!(engine.press_key("cmd+q", None, None, false).await.is_err());

        engine.set_confirm_hook(Some(Arc::new(|_act, _det| true)));
        assert!(engine.press_key("cmd+q", None, None, false).await.is_ok());
    }
}
