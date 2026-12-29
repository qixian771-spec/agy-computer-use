use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current Unix epoch timestamp in seconds (fractional).
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub left: i32,
    #[serde(default)]
    pub top: i32,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub is_foreground: bool,
    #[serde(default)]
    pub is_minimized: bool,
}

impl WindowInfo {
    pub fn display_name(&self) -> String {
        let mut label_title = if !self.title.trim().is_empty() {
            self.title.trim().to_string()
        } else if !self.app.trim().is_empty() {
            self.app.trim().to_string()
        } else {
            format!("Window {}", self.window_id)
        };
        if label_title.chars().count() > 56 {
            label_title = format!("{}...", label_title.chars().take(53).collect::<String>());
        }
        if !self.app.trim().is_empty() {
            format!("[{}] {}", self.app.trim(), label_title)
        } else {
            label_title
        }
    }

    pub fn to_display_json(&self) -> Value {
        json!({
            "window_id": self.window_id,
            "pid": self.pid,
            "app": self.app,
            "title": self.title,
            "left": self.left,
            "top": self.top,
            "width": self.width,
            "height": self.height,
            "is_foreground": self.is_foreground,
            "is_minimized": self.is_minimized,
            "display_name": self.display_name(),
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiElementInfo {
    #[serde(default)]
    pub index: usize,
    #[serde(rename = "ref", default)]
    pub ref_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(alias = "norm_x", default)]
    pub x: i32,
    #[serde(alias = "norm_y", default)]
    pub y: i32,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub source: String,
}

impl UiElementInfo {
    pub fn ensure_ref(&mut self) {
        if self.ref_id.is_empty() && self.index > 0 {
            self.ref_id = format!("e{}", self.index);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuthGate {
    #[serde(default)]
    pub needed: bool,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureOptions {
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default = "default_monitor")]
    pub monitor: u32,
    #[serde(default = "default_max_dim")]
    pub max_dim: u32,
    /// JPEG quality in 1..=100 (default 74).
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default = "default_true")]
    pub draw_grid: bool,
    #[serde(default = "default_true")]
    pub draw_cursor: bool,
    #[serde(default = "default_mid")]
    pub cursor_x: i32,
    #[serde(default = "default_mid")]
    pub cursor_y: i32,
    #[serde(default = "default_true")]
    pub is_silent: bool,
    #[serde(default)]
    pub marker: Option<(i32, i32)>,
    /// Optional normalized ROI crop `[x1, y1, x2, y2]` in 0..=1000 space.
    #[serde(default)]
    pub crop: Option<[f64; 4]>,
    #[serde(default)]
    pub if_changed_since_hash: Option<String>,
}

fn default_monitor() -> u32 {
    1
}
fn default_max_dim() -> u32 {
    1280
}
fn default_quality() -> u8 {
    74
}
fn default_true() -> bool {
    true
}
fn default_mid() -> i32 {
    500
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            window_id: None,
            monitor: 1,
            max_dim: 1280,
            quality: 74,
            draw_grid: true,
            draw_cursor: true,
            cursor_x: 500,
            cursor_y: 500,
            is_silent: true,
            marker: None,
            crop: None,
            if_changed_since_hash: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CaptureResult {
    #[serde(default)]
    pub jpeg_base64: String,
    #[serde(default)]
    pub image_width: u32,
    #[serde(default)]
    pub image_height: u32,
    #[serde(default)]
    pub logical_width: u32,
    #[serde(default)]
    pub logical_height: u32,
    #[serde(default)]
    pub monitor_index: u32,
    #[serde(default)]
    pub cursor_norm_x: i32,
    #[serde(default)]
    pub cursor_norm_y: i32,
    #[serde(default)]
    pub timestamp: f64,
    #[serde(default)]
    pub execution_mode: String,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub window_title: String,
    #[serde(default)]
    pub auth_gate: Option<AuthGate>,
    #[serde(default)]
    pub frame_hash: String,
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default)]
    pub capture_ms: f64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub session_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub dom_hash: String,
    #[serde(default)]
    pub frame_hash: String,
    #[serde(default)]
    pub focused_ref: Option<String>,
    #[serde(default)]
    pub auth_gate: Option<AuthGate>,
    #[serde(default)]
    pub elements: Vec<UiElementInfo>,
    #[serde(default)]
    pub elapsed_ms: f64,
    #[serde(default)]
    pub ocr_used: bool,
    #[serde(default)]
    pub ocr_cached: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangeBaseline {
    #[serde(default)]
    pub frame_hash: String,
    #[serde(default)]
    pub tiles: Vec<u8>,
    #[serde(default)]
    pub dom_hash: String,
    #[serde(default)]
    pub load_ts: f64,
    #[serde(default)]
    pub timestamp: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangeResult {
    #[serde(default)]
    pub changed: bool,
    #[serde(default)]
    pub frame_hash: String,
    #[serde(default)]
    pub dom_hash: String,
    #[serde(default)]
    pub diff_pct: f64,
    #[serde(default)]
    pub elapsed_ms: f64,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SemanticActResult {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub matched_ref: Option<String>,
    #[serde(default)]
    pub matched_name: Option<String>,
    #[serde(default)]
    pub matched_role: Option<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub stealth_used: bool,
    #[serde(default)]
    pub elapsed_ms: f64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnnotationItem {
    #[serde(default)]
    pub x1: f64,
    #[serde(default)]
    pub y1: f64,
    #[serde(default)]
    pub x2: f64,
    #[serde(default)]
    pub y2: f64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub step: Option<u32>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub style: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HudTargetMeta {
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub window_id_int: u32,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub bounds: Option<[f64; 4]>,
    #[serde(default)]
    pub inset_top: f64,
    #[serde(default)]
    pub content_size: Option<[f64; 2]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonitorGeometry {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub left: i32,
    #[serde(default)]
    pub top: i32,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub logical_left: f64,
    #[serde(default)]
    pub logical_top: f64,
    #[serde(default)]
    pub logical_width: f64,
    #[serde(default)]
    pub logical_height: f64,
    #[serde(default)]
    pub scale_x: f64,
    #[serde(default)]
    pub scale_y: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionState {
    pub session_id: String,
    #[serde(default)]
    pub execution_mode: String,
    #[serde(default)]
    pub bound_window_id: Option<String>,
    #[serde(default)]
    pub window: Option<WindowInfo>,
    #[serde(default)]
    pub watching_window: bool,
    #[serde(default)]
    pub cursor_x: i32,
    #[serde(default)]
    pub cursor_y: i32,
    #[serde(default)]
    pub last_frame_hash: String,
    #[serde(default)]
    pub cached_element_count: usize,
}
