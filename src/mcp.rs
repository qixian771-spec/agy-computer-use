//! AGY Computer Use v5.0 — Pure Rust async Tokio MCP stdio JSON-RPC 2.0 server.
//!
//! * Newline-delimited JSON-RPC over stdin/stdout (stdout is reserved exclusively for protocol
//!   frames; all diagnostics go to stderr).
//! * Lifecycle methods (`initialize`, `ping`, `tools/list`, `resources/list`, ...) are answered
//!   inline on the reader task.
//! * EVERY `tools/call` is spawned onto its own Tokio task (bounded by a 16-permit semaphore) and
//!   responses are written through a shared `tokio::sync::Mutex<Stdout>`, so 10+ parallel tool
//!   calls run truly concurrently with zero head-of-line blocking.
//! * Compatible with handshake MCP (2024-11-05 .. 2025-11-25) and stateless MCP (2026-07-28).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Semaphore};

use crate::engine::{is_emergency_stop, DesktopEngine, EmergencyStopError};

pub const SERVER_NAME: &str = "agy-computer-use";
pub const SERVER_VERSION: &str = "5.0.0";
pub const SUPPORTED_VERSIONS: [&str; 5] = [
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    "2026-07-28",
];
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";
/// Max number of `tools/call` requests executing concurrently.
pub const MAX_CONCURRENT_TOOL_CALLS: usize = 16;
/// Auto-unlock cooldown after an emergency stop (Double-Esc / HUD Stop).
const AUTO_COOLDOWN_MS: u64 = 6_000;

pub const SERVER_INSTRUCTIONS: &str = concat!(
    "AGY Computer Use v5.0 (Pure Rust Single-Binary Millisecond Kernel + 10-Way Parallel Edition) delivers ",
    "sub-5ms in-process ScreenCaptureKit capture, native macOS AXUIElement + Apple Neural Engine Vision OCR control ",
    "(works on Finder, System Settings, WeChat, Electron, Chrome), Tokio-async pipelined CDP, 10-way concurrent ",
    "parallel lanes, FlashCUA-style compact RIL scripts, and a MacBook Dynamic Island HUD with Double-Esc emergency stop.\n",
    "SPEED & WORKFLOW RULES:\n",
    "1. STRUCTURED-FIRST FAST PATH: Use `computer_snapshot` (~10ms, zero image tokens) to inspect ",
    "`@e1..@e55` controls, and target them semantically via `computer_click(target='发送')` / ",
    "`computer_type(target='@e4', text='...', press_enter=True)` or `observe='ax'` instead of taking ",
    "full screenshots on every step!\n",
    "2. ONE-SHOT RIL COMBOS: Chain multi-step workflows in a single `computer_run(script=...)` call ",
    "(e.g. `open \"https://bilibili.com\"; fill \"搜索\" \"AI\" enter; wait_for \"综合\" 2000`).\n",
    "3. 10-WAY PARALLEL LANES: For multi-site research, batch checking, or multi-window workflows, ",
    "use `computer_parallel(tasks=[...])` (up to 10 concurrent silent lanes!) or pass distinct `session_id` ",
    "values in parallel tool calls (16 concurrent tool calls supported).\n",
    "4. SILENT NATIVE MAC APPS: Native macOS apps use zero-focus-steal `AXPress`/`AXSetValue`; for ",
    "stubborn custom-canvas apps (like WeChat/Qt) pass `stealth_focus=True` (35ms micro-tap & restore).\n",
    "5. LOGIN / CAPTCHA HANDOFF: NEVER solve CAPTCHAs or enter credentials yourself! Call ",
    "`computer_wait_for_user_auth` immediately so the Dynamic Island wakes the user & auto-resumes.\n",
    "6. GUIDE MODE (NO MOUSE STEAL): Use `computer_annotate` to highlight UI buttons with glowing ",
    "click-through rings/labels on screen without moving the user's mouse."
);

// ---------------------------------------------------------------------------------------------
// Tool schema (identical names & input schemas to v4.0 `mcp_server.py`)
// ---------------------------------------------------------------------------------------------

/// The 22 v4.0-compatible tool definitions.
pub fn tools_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(build_tools_schema)
}

/// Names of all exposed tools (in schema order).
pub fn tool_names() -> Vec<String> {
    tools_schema()
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn build_tools_schema() -> Value {
    json!([
        {
            "name": "computer_open_silent",
            "description": "DEFAULT START TOOL: Open a URL (in an isolated CDP silent browser lane, <60ms for additional parallel lanes!) or launch a desktop app silently WITHOUT stealing focus, bind to its window, and return a fast snapshot or screenshot + window_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "URL or desktop app name/path (e.g. 'WeChat', 'Finder')."},
                    "watch": {"type": "boolean", "default": false},
                    "session_id": {"type": "string", "description": "Optional parallel lane ID (e.g. 'lane-1'..'lane-10')."},
                    "new_lane": {"type": "boolean", "description": "True = always spawn a new independent parallel browser lane.", "default": false},
                    "isolated_profile": {"type": "boolean", "description": "True = separate browser profile/cookies directory for this lane.", "default": false},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["target"]
            }
        },
        {
            "name": "computer_snapshot",
            "description": "ULTRA-FAST (~10ms, ZERO IMAGE TOKENS) STRUCTURED UI SNAPSHOT: Returns `@e1..@e55` interactive elements with exact [0, 1000] coords, roles, labels, values & focused ref across Chromium CDP DOM, macOS AXUIElement + Neural Engine Vision OCR (WeChat/Finder/Settings), and Windows controls. Prefer this over full screenshots whenever possible!",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "max_items": {"type": "integer", "default": 55},
                    "include_static_text": {"type": "boolean", "default": false}
                }
            }
        },
        {
            "name": "computer_run",
            "description": "FLASHCUA-STYLE COMPACT RIL MICRO-DSL: Run a multi-step semantic + coordinate workflow in ONE local millisecond burst! Supported commands (newline or `;` separated): `open \"url_or_app\"`, `bind \"App\"`, `click @e5` | `click \"搜索\"` | `click 510,145`, `dclick ...`, `rclick ...`, `fill \"搜索\" \"AI\" clear enter`, `type \"hi\" enter`, `key cmd+l`, `scroll down 6`, `drag 200,300 600,300`, `wait_for \"结果\" 2000`, `wait_change 350`, `sleep 150`, `annotate 510,145 \"点这里\"`. Append `stealth` for stubborn Qt/WeChat widgets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "script": {"type": "string", "description": "Compact RIL script (newline or ';' separated)."},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "observe": {"type": "string", "enum": ["ax", "image", "auto", "none"], "default": "ax"},
                    "monitor": {"type": "integer", "default": 1}
                },
                "required": ["script"]
            }
        },
        {
            "name": "computer_parallel",
            "description": "10-WAY PARALLEL ORCHESTRATOR: Execute up to 10 independent silent browser tabs or native desktop window workflows CONCURRENTLY in a single tool call! Each task in `tasks` may specify `session_id`, `open` (URL/app), `bind`, `script` (RIL DSL), `actions`, and `observe` ('ax' default for ~10ms text controls, 'image', or 'none').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "Up to 10-12 parallel lane task objects.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "session_id": {"type": "string"},
                                "open": {"type": "string"},
                                "bind": {"type": "string"},
                                "window_id": {"type": "string"},
                                "script": {"type": "string"},
                                "actions": {"type": "array", "items": {"type": "object"}},
                                "observe": {"type": "string", "enum": ["ax", "image", "none"], "default": "ax"},
                                "isolated_profile": {"type": "boolean", "default": false}
                            }
                        }
                    },
                    "max_concurrency": {"type": "integer", "default": 10},
                    "default_observe": {"type": "string", "enum": ["ax", "image", "none"], "default": "ax"}
                },
                "required": ["tasks"]
            }
        },
        {
            "name": "computer_annotate",
            "description": "SKYDIVE GUIDE MODE (CLICK-THROUGH SCREEN ANNOTATIONS, <5ms): Draw glowing target rings, highlight boxes & numbered callout labels on the user's screen or target window WITHOUT moving their mouse or stealing focus! Pass `clear=true` to remove annotations immediately.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "description": "List of {x, y, label, w?, h?, color? ('cyan'|'amber'|'emerald'|'red'), kind? ('ring'|'box')} in [0,1000].",
                        "items": {"type": "object"}
                    },
                    "clear": {"type": "boolean", "default": false},
                    "duration_sec": {"type": "number", "default": 6.0},
                    "banner": {"type": "string"},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"}
                }
            }
        },
        {
            "name": "computer_wait_for_user_auth",
            "description": "LOGIN / QR SCAN / OAUTH / CAPTCHA HANDOFF VIA MACBOOK DYNAMIC ISLAND: Call whenever a site/app needs login, QR scan, SMS/2FA, OAuth consent, or CAPTCHA verification.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "reason": {"type": "string"},
                    "auto_pop_window": {"type": "boolean", "default": true},
                    "timeout_sec": {"type": "number", "default": 180},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"}
                }
            }
        },
        {
            "name": "computer_list_windows",
            "description": "List all open application windows (~5ms native) plus active parallel sessions.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "computer_bind_window",
            "description": "Lock a session lane onto a specific open window by `window_id` or title/app substring (pre-warms ScreenCaptureKit hot stream automatically). Pass 'desktop' to unbind.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_window": {"type": "string"},
                    "execution_mode": {"type": "string", "enum": ["silent_window", "foreground_live"], "default": "silent_window"},
                    "session_id": {"type": "string"},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["target_window"]
            }
        },
        {
            "name": "computer_watch_window",
            "description": "Bring bound silent window to front (`watch=true`) or tuck back silently (`watch=false`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "watch": {"type": "boolean"},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"}
                },
                "required": ["watch"]
            }
        },
        {
            "name": "computer_sessions",
            "description": "Manage 10-way parallel session lanes (`list`, `close`, `close_all`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "close", "close_all"], "default": "list"},
                    "session_id": {"type": "string"}
                }
            }
        },
        {
            "name": "computer_tabs",
            "description": "Manage silent browser tabs (`list`, `new`, `switch`, `close`).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "new", "switch", "close"], "default": "list"},
                    "target": {"type": "string", "description": "URL for 'new', or tab index/title/url substring for 'switch', or window_id for 'close'."},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"}
                }
            }
        },
        {
            "name": "computer_batch",
            "description": "HIGH-SPEED MULTI-STEP BURST: Execute 2..20 UI actions in one rapid burst with smart settle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "actions": {"type": "array", "items": {"type": "object"}},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["actions"]
            }
        },
        {
            "name": "computer_screenshot",
            "description": "SUB-6ms GPU SCREENSHOT: Capture bound silent window or display via ScreenCaptureKit/CDP. Supports `crop=[x1,y1,x2,y2]` for Retina ROI zoom and `if_changed=true` (0.3ms skip when unchanged!).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "monitor": {"type": "integer", "default": 1},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "force_desktop": {"type": "boolean", "default": false},
                    "draw_grid": {"type": "boolean", "default": true},
                    "crop": {
                        "type": "array",
                        "description": "Optional [x1, y1, x2, y2] ROI in [0, 1000] for crisp Retina detail zoom.",
                        "items": {"type": "number"}
                    },
                    "if_changed": {"type": "boolean", "description": "Skip returning image bytes if pixels are unchanged (0.3ms).", "default": false},
                    "max_dim": {"type": "integer", "default": 1280},
                    "quality": {"type": "integer", "default": 74}
                }
            }
        },
        {
            "name": "computer_click",
            "description": "SEMANTIC OR COORDINATE CLICK: Click by semantic `target` ('@e12' or visible label like '发送'/'搜索'), `element_index`, or normalized (x, y) in [0, 1000]. Uses zero-focus-steal AXPress/CDP first; pass `stealth_focus=true` for stubborn Qt/WeChat canvas widgets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Preferred: '@e12' ref or visible button/text label."},
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "element_index": {"type": "integer"},
                    "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
                    "clicks": {"type": "integer", "default": 1},
                    "stealth_focus": {"type": "boolean", "default": false},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "roi", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                }
            }
        },
        {
            "name": "computer_type",
            "description": "SEMANTIC OR COORDINATE UNICODE INPUT: Type Chinese/English/Emoji silently via AXSetValue or CDP Input.insertText (zero clipboard pollution!). Supports `target` ('@e4' or input label).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "target": {"type": "string", "description": "Preferred: '@e4' ref or input placeholder/label."},
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "element_index": {"type": "integer"},
                    "clear_first": {"type": "boolean", "default": false},
                    "press_enter": {"type": "boolean", "default": false},
                    "stealth_focus": {"type": "boolean", "default": false},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["text"]
            }
        },
        {
            "name": "computer_key",
            "description": "Press a single key or shortcut combo ('enter', 'esc', 'tab', 'ctrl+l', 'cmd+t').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "keys": {"type": "string"},
                    "stealth_focus": {"type": "boolean", "default": false},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["keys"]
            }
        },
        {
            "name": "computer_scroll",
            "description": "Scroll wheel up, down, left, or right silently in bound window or at (x, y).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["down", "up", "left", "right"], "default": "down"},
                    "ticks": {"type": "integer", "default": 5},
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                }
            }
        },
        {
            "name": "computer_drag",
            "description": "Drag from (start_x, start_y) to (end_x, end_y) in [0, 1000].",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "start_x": {"type": "number"},
                    "start_y": {"type": "number"},
                    "end_x": {"type": "number"},
                    "end_y": {"type": "number"},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["start_x", "start_y", "end_x", "end_y"]
            }
        },
        {
            "name": "computer_move",
            "description": "Move cursor to hover at normalized (x, y) in [0, 1000] without clicking.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "return_screenshot": {"type": "boolean", "default": false}
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "computer_open",
            "description": "Open a URL or desktop application (uses silent background window by default).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {"type": "string"},
                    "silent": {"type": "boolean", "default": true},
                    "watch": {"type": "boolean", "default": false},
                    "session_id": {"type": "string"},
                    "new_lane": {"type": "boolean", "default": false},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"},
                    "return_screenshot": {"type": "boolean", "default": true}
                },
                "required": ["target"]
            }
        },
        {
            "name": "computer_wait",
            "description": "Wait for UI text (`wait_for`), visual change (`wait_change`), or N seconds, then return snapshot/screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seconds": {"type": "number", "default": 0.4},
                    "wait_for": {"type": "string", "description": "Optional text to wait for in AX/DOM (exits immediately when found!)."},
                    "timeout_ms": {"type": "number", "default": 2500},
                    "window_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "monitor": {"type": "integer", "default": 1},
                    "observe": {"type": "string", "enum": ["auto", "ax", "image", "none"], "default": "auto"}
                }
            }
        },
        {
            "name": "computer_screen_info",
            "description": "Inspect v5.0 native kernel status, active ScreenCaptureKit streams, parallel sessions, and monitors.",
            "inputSchema": {"type": "object", "properties": {}}
        }
    ])
}

// ---------------------------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------------------------

/// Lenient, typed view over a `tools/call` `arguments` object (accepts numeric strings, etc.).
#[derive(Clone, Copy)]
pub struct Args<'a>(pub &'a Map<String, Value>);

impl<'a> Args<'a> {
    pub fn has(&self, key: &str) -> bool {
        self.0.get(key).map(|v| !v.is_null()).unwrap_or(false)
    }

    pub fn raw(&self, key: &str) -> Option<&'a Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    /// Trimmed non-empty string (numbers are stringified).
    pub fn str_opt(&self, key: &str) -> Option<String> {
        match self.raw(key)? {
            Value::String(s) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    /// Raw (untrimmed) string, used for user text payloads.
    pub fn text(&self, key: &str) -> Option<String> {
        match self.raw(key)? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    pub fn str_or(&self, key: &str, default: &str) -> String {
        self.str_opt(key).unwrap_or_else(|| default.to_string())
    }

    pub fn f64_opt(&self, key: &str) -> Option<f64> {
        match self.raw(key)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
        .filter(|v| v.is_finite())
    }

    pub fn f64_or(&self, key: &str, default: f64) -> f64 {
        self.f64_opt(key).unwrap_or(default)
    }

    pub fn i64_opt(&self, key: &str) -> Option<i64> {
        self.f64_opt(key).map(|v| v.round() as i64)
    }

    pub fn i64_or(&self, key: &str, default: i64) -> i64 {
        self.i64_opt(key).unwrap_or(default)
    }

    pub fn bool_or(&self, key: &str, default: bool) -> bool {
        match self.raw(key) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(default),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" | "" => false,
                _ => default,
            },
            _ => default,
        }
    }

    pub fn array(&self, key: &str) -> Vec<Value> {
        self.raw(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// `crop=[x1,y1,x2,y2]` in 0..1000 (ignored unless exactly 4 finite numbers).
    pub fn crop(&self, key: &str) -> Option<[f64; 4]> {
        let arr = self.raw(key)?.as_array()?;
        if arr.len() != 4 {
            return None;
        }
        let mut out = [0.0f64; 4];
        for (i, v) in arr.iter().enumerate() {
            out[i] = match v {
                Value::Number(n) => n.as_f64()?,
                Value::String(s) => s.trim().parse().ok()?,
                _ => return None,
            };
            if !out[i].is_finite() {
                return None;
            }
        }
        Some(out)
    }
}

/// Observation mode returned after a tool executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observe {
    Ax,
    Image,
    Roi,
    None,
}

impl Observe {
    pub fn as_str(self) -> &'static str {
        match self {
            Observe::Ax => "ax",
            Observe::Image => "image",
            Observe::Roi => "roi",
            Observe::None => "none",
        }
    }
}

/// Mirrors v4.0 `_resolve_observe_mode`: explicit `ax|image|roi|none` wins; `auto` (or missing)
/// falls back to `return_screenshot` (default `default_want_shot`).
pub fn resolve_observe(args: Args<'_>, default_want_shot: bool) -> Observe {
    if let Some(obs) = args.str_opt("observe") {
        match obs.to_ascii_lowercase().as_str() {
            "ax" => return Observe::Ax,
            "image" => return Observe::Image,
            "roi" => return Observe::Roi,
            "none" => return Observe::None,
            _ => {}
        }
    }
    if args.bool_or("return_screenshot", default_want_shot) {
        Observe::Image
    } else {
        Observe::None
    }
}

/// ROI crop box (±220 in 0..1000 space) centered on the last action point.
pub fn roi_crop(cx: f64, cy: f64) -> [f64; 4] {
    [
        (cx - 220.0).max(0.0),
        (cy - 220.0).max(0.0),
        (cx + 220.0).min(1000.0),
        (cy + 220.0).min(1000.0),
    ]
}

// ---------------------------------------------------------------------------------------------
// Content block helpers
// ---------------------------------------------------------------------------------------------

pub fn text_block(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

pub fn image_block(b64: impl Into<String>) -> Value {
    json!({"type": "image", "data": b64.into(), "mimeType": "image/jpeg"})
}

pub fn json_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

pub fn json_pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".to_string())
}

pub fn tool_result(blocks: Vec<Value>, is_error: bool) -> Value {
    json!({"content": blocks, "isError": is_error})
}

pub fn tool_error(msg: impl Into<String>) -> Value {
    tool_result(vec![text_block(msg)], true)
}

fn vstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn vnum(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn vbool(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        _ => false,
    }
}

fn vok(v: &Value) -> bool {
    v.get("ok").and_then(Value::as_bool).unwrap_or(true)
}

fn fmt_num(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                let s = format!("{:.2}", f);
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            }
        }
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => "0".to_string(),
    }
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `[e3*]button:'发送' val='..'@(510,145)` compact element listing.
pub fn format_elements_compact(elems: &[Value], limit: usize) -> String {
    elems
        .iter()
        .take(limit)
        .map(|e| {
            let ref_s = match e.get("ref").and_then(Value::as_str) {
                Some(r) if !r.is_empty() => r.trim_start_matches('@').to_string(),
                _ => format!("e{}", fmt_num(e, "index")),
            };
            let role = match e.get("role").and_then(Value::as_str) {
                Some(r) if !r.is_empty() => r.to_string(),
                _ => "el".to_string(),
            };
            let name = truncate_chars(&vstr(e, "name"), 36);
            let val = truncate_chars(&vstr(e, "value"), 24);
            let val_s = if val.is_empty() { String::new() } else { format!(" val='{}'", val) };
            let foc = if vbool(e, "focused") { "*" } else { "" };
            format!(
                "[{}{}]{}:'{}'{}@({},{})",
                ref_s,
                foc,
                role,
                name,
                val_s,
                fmt_num(e, "x"),
                fmt_num(e, "y")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn auth_gate_hint(gate: Option<&Value>, strong: bool) -> String {
    match gate {
        Some(g) if vbool(g, "needed") => {
            if strong {
                format!(
                    "\n[AUTH/VERIFY GATE DETECTED ({}): {} — DO NOT enter passwords or solve CAPTCHAs yourself! Call `computer_wait_for_user_auth` immediately!]",
                    vstr(g, "kind"),
                    vstr(g, "reason")
                )
            } else {
                format!(
                    "\n[AUTH/VERIFY GATE DETECTED ({}): {} — Call `computer_wait_for_user_auth` immediately!]",
                    vstr(g, "kind"),
                    vstr(g, "reason")
                )
            }
        }
        _ => String::new(),
    }
}

fn window_change_warning(res: &Value) -> String {
    if !vbool(res, "window_changed") {
        return String::new();
    }
    if let Some(aw) = res.get("active_window").and_then(Value::as_object) {
        let wid = aw.get("window_id").and_then(Value::as_str).unwrap_or("");
        let app = aw.get("app").and_then(Value::as_str).unwrap_or("");
        let title = aw.get("title").and_then(Value::as_str).unwrap_or("");
        return format!(
            "\n[ACTIVE WINDOW CHANGED -> #{wid} [{app}] '{title}' — call `computer_snapshot` to refresh controls before clicking old coordinates!]"
        );
    }
    "\n[ACTIVE WINDOW CHANGED — call `computer_snapshot` before reusing old coordinates!]".into()
}

/// Render a snapshot (SnapshotResult-shaped JSON) into a compact zero-image text block.
pub fn snapshot_blocks(snap: &Value, max_items: usize) -> Vec<Value> {
    if !vbool(snap, "ok") {
        return vec![text_block(json_text(snap))];
    }
    let empty = Vec::new();
    let elems = snap.get("elements").and_then(Value::as_array).unwrap_or(&empty);
    let url = vstr(snap, "url");
    let url_s = if url.is_empty() { String::new() } else { format!(" url={}", url) };
    let mut lane = vstr(snap, "session_id");
    if lane.is_empty() {
        lane = "default".into();
    }
    let mut title = vstr(snap, "window_title");
    if title.is_empty() {
        title = vstr(snap, "title");
    }
    let mut backend = vstr(snap, "backend");
    if backend.is_empty() {
        backend = vstr(snap, "source");
    }
    let ocr_s = if vbool(snap, "ocr_used") {
        if vbool(snap, "ocr_cached") { " ocr=cached" } else { " ocr=vision" }
    } else {
        ""
    };
    let text = format!(
        "[UI Snapshot lane={} win=#{} '{}'{} backend={}{} elapsed={}ms count={} focused={}]\nControls: {}{}",
        lane,
        vstr(snap, "window_id"),
        title,
        url_s,
        backend,
        ocr_s,
        fmt_num(snap, "elapsed_ms"),
        elems.len(),
        vstr(snap, "focused_ref"),
        format_elements_compact(elems, max_items),
        auth_gate_hint(snap.get("auth_gate"), false)
    );
    vec![text_block(text)]
}

/// Render a screenshot (CaptureResult-shaped JSON) into text + image blocks.
pub fn screenshot_blocks(shot: &Value, cached_elems: &[Value]) -> Vec<Value> {
    let auth_hint = auth_gate_hint(shot.get("auth_gate"), true);
    let wid = vstr(shot, "window_id");
    let mut lane = vstr(shot, "session_id");
    if lane.is_empty() {
        lane = "default".into();
    }
    if vbool(shot, "unchanged") {
        return vec![text_block(format!(
            "[UNCHANGED in {}ms | hash={} | lane={} win=#{} — zero redundant image bytes]{}",
            fmt_num(shot, "capture_ms"),
            vstr(shot, "frame_hash"),
            lane,
            if wid.is_empty() { "desktop".to_string() } else { wid.clone() },
            auth_hint
        ))];
    }
    let mut blocks = Vec::with_capacity(2);
    if !wid.is_empty() {
        let elem_hint = if cached_elems.is_empty() {
            String::new()
        } else {
            format!("\n[Controls: {}]", format_elements_compact(cached_elems, 18))
        };
        blocks.push(text_block(format!(
            "[Silent Window #{} lane={} '{}': size={}x{}, image={}x{}, capture={}ms ({}), cursor=({},{})]{}{}",
            wid,
            lane,
            vstr(shot, "window_title"),
            fmt_num(shot, "logical_width"),
            fmt_num(shot, "logical_height"),
            fmt_num(shot, "image_width"),
            fmt_num(shot, "image_height"),
            fmt_num(shot, "capture_ms"),
            vstr(shot, "source"),
            fmt_num(shot, "cursor_norm_x"),
            fmt_num(shot, "cursor_norm_y"),
            elem_hint,
            auth_hint
        )));
    } else {
        blocks.push(text_block(format!(
            "[Desktop Screen #{}: logical={}x{}, image={}x{}, capture={}ms ({}), cursor=({},{})]{}",
            fmt_num(shot, "monitor_index"),
            fmt_num(shot, "logical_width"),
            fmt_num(shot, "logical_height"),
            fmt_num(shot, "image_width"),
            fmt_num(shot, "image_height"),
            fmt_num(shot, "capture_ms"),
            vstr(shot, "source"),
            fmt_num(shot, "cursor_norm_x"),
            fmt_num(shot, "cursor_norm_y"),
            auth_hint
        )));
    }
    let b64 = vstr(shot, "jpeg_base64");
    if !b64.is_empty() {
        blocks.push(image_block(b64));
    }
    blocks
}

// ---------------------------------------------------------------------------------------------
// JSON-RPC lifecycle
// ---------------------------------------------------------------------------------------------

fn is_stateless(params: &Value) -> bool {
    params
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(Value::as_str)
        == Some(STATELESS_PROTOCOL_VERSION)
}

/// Decorate results for stateless MCP 2026-07-28 requests (`resultType` + `_meta.serverInfo`).
pub fn decorate_modern_result(mut result: Value, params: &Value) -> Value {
    if is_stateless(params) {
        if let Some(obj) = result.as_object_mut() {
            obj.entry("resultType").or_insert_with(|| json!("complete"));
            obj.entry("_meta").or_insert_with(|| {
                json!({"io.modelcontextprotocol/serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION}})
            });
        }
    }
    result
}

pub fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
    let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
        requested
    } else {
        DEFAULT_PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": negotiated,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
        "instructions": SERVER_INSTRUCTIONS,
    })
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// Handle every non-`tools/call` method synchronously. Returns `None` for notifications.
pub fn handle_lifecycle(method: &str, id: Option<&Value>, params: &Value) -> Option<Value> {
    let id = id.filter(|v| !v.is_null())?;
    let resp = match method {
        "initialize" => rpc_result(id, initialize_result(params)),
        "ping" => rpc_result(id, decorate_modern_result(json!({}), params)),
        "tools/list" => rpc_result(
            id,
            decorate_modern_result(json!({"tools": tools_schema()}), params),
        ),
        "resources/list" => rpc_result(id, decorate_modern_result(json!({"resources": []}), params)),
        "resources/templates/list" => rpc_result(
            id,
            decorate_modern_result(json!({"resourceTemplates": []}), params),
        ),
        "prompts/list" => rpc_result(id, decorate_modern_result(json!({"prompts": []}), params)),
        "logging/setLevel" => rpc_result(id, decorate_modern_result(json!({}), params)),
        other => rpc_error(id, -32601, format!("Method not found: {}", other)),
    };
    Some(resp)
}

// ---------------------------------------------------------------------------------------------
// Emergency-stop cooldown (mirrors v4.0 `_check_cooldown`)
// ---------------------------------------------------------------------------------------------

static STOP_TRIGGERED_AT_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn mark_stop_triggered() {
    STOP_TRIGGERED_AT_MS.store(now_ms(), Ordering::SeqCst);
}

fn is_emergency_stop_error(err: &anyhow::Error) -> bool {
    if is_emergency_stop(err) {
        return true;
    }
    let s = format!("{:#}", err).to_ascii_lowercase();
    s.contains("emergency stop") || s.contains("emergency_stop") || s.contains("急停")
}

fn check_cooldown(engine: &DesktopEngine) -> anyhow::Result<()> {
    if engine.is_stopped() {
        let now = now_ms();
        let triggered = STOP_TRIGGERED_AT_MS.load(Ordering::SeqCst);
        if triggered == 0 {
            let _ = STOP_TRIGGERED_AT_MS.compare_exchange(
                0,
                now,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            let remain = (AUTO_COOLDOWN_MS / 1000).max(1);
            return Err(EmergencyStopError(format!(
                "检测到紧急急停，自动化已锁定（剩余冷却 {remain}s）。请等待用户新指令。"
            ))
            .into());
        }
        let elapsed = now.saturating_sub(triggered);
        if elapsed >= AUTO_COOLDOWN_MS {
            engine.reset_emergency_stop();
            STOP_TRIGGERED_AT_MS.store(0, Ordering::SeqCst);
        } else {
            let remain = ((AUTO_COOLDOWN_MS.saturating_sub(elapsed) + 500) / 1000).max(1);
            return Err(EmergencyStopError(format!(
                "检测到紧急急停，自动化已锁定（剩余冷却 {remain}s）。请等待用户新指令。"
            ))
            .into());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Stdio server
// ---------------------------------------------------------------------------------------------

async fn send_frame<W: AsyncWrite + Unpin>(out: &Arc<Mutex<W>>, payload: &Value) {
    let mut line = match serde_json::to_string(payload) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[agy-computer-use] failed to serialize JSON-RPC frame: {e}");
            return;
        }
    };
    line.push('\n');
    let mut w = out.lock().await;
    if let Err(e) = w.write_all(line.as_bytes()).await {
        eprintln!("[agy-computer-use] stdout write error: {e}");
        return;
    }
    let _ = w.flush().await;
}

/// Run the MCP stdio JSON-RPC 2.0 server until stdin closes.
pub async fn run_mcp_stdio(engine: Arc<DesktopEngine>) -> anyhow::Result<()> {
    let reader = BufReader::new(tokio::io::stdin());
    let writer: tokio::io::Stdout = tokio::io::stdout();
    run_mcp_io(engine, reader, writer).await
}

/// Transport-generic MCP JSON-RPC 2.0 loop (used by `run_mcp_stdio` and in-memory async tests).
pub async fn run_mcp_io<R, W>(
    engine: Arc<DesktopEngine>,
    reader: R,
    writer: W,
) -> anyhow::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let out: Arc<Mutex<W>> = Arc::new(Mutex::new(writer));
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
    let mut lines = reader.lines();
    let mut inflight = tokio::task::JoinSet::new();

    eprintln!(
        "[agy-computer-use] MCP v{} stdio server ready ({} tools, {} concurrent tool lanes)",
        SERVER_VERSION,
        tools_schema().as_array().map(|a| a.len()).unwrap_or(0),
        MAX_CONCURRENT_TOOL_CALLS
    );

    loop {
        // Reap finished tool tasks opportunistically so the JoinSet never grows unbounded.
        while inflight.try_join_next().is_some() {}

        let line = match lines.next_line().await {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => {
                eprintln!("[agy-computer-use] stdin read error: {e}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                send_frame(
                    &out,
                    &rpc_error(&Value::Null, -32700, format!("Parse error: {e}")),
                )
                .await;
                continue;
            }
        };
        if !msg.is_object() {
            continue;
        }
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let id = msg.get("id").cloned().filter(|v| !v.is_null());

        if method == "tools/call" {
            let Some(id) = id else { continue };
            let engine = engine.clone();
            let out = out.clone();
            let semaphore = semaphore.clone();
            inflight.spawn(async move {
                let _permit = match semaphore.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return,
                };
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let empty = Map::new();
                let args_map = params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                // Run the tool on a nested task so a panic is reported instead of dropping the reply.
                let eng = engine.clone();
                let name2 = name.clone();
                let args_owned = args_map.clone();
                let joined =
                    tokio::spawn(async move { execute_tool(&eng, &name2, Args(&args_owned)).await })
                        .await;
                let frame = match joined {
                    Ok(res) => rpc_result(&id, decorate_modern_result(res, &params)),
                    Err(e) => {
                        eprintln!("[agy-computer-use] tool {name} panicked: {e}");
                        rpc_error(&id, -32603, format!("Tool {name} panicked: {e}"))
                    }
                };
                send_frame(&out, &frame).await;
            });
        } else if let Some(resp) = handle_lifecycle(&method, id.as_ref(), &params) {
            send_frame(&out, &resp).await;
        }
    }

    // stdin closed: let in-flight tool calls finish delivering their replies.
    while inflight.join_next().await.is_some() {}
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Observation helpers
// ---------------------------------------------------------------------------------------------

async fn append_ax_blocks(
    engine: &Arc<DesktopEngine>,
    blocks: &mut Vec<Value>,
    window_id: Option<&str>,
    session_id: Option<&str>,
    max_items: usize,
    include_static_text: bool,
) -> anyhow::Result<()> {
    let snap = engine
        .snapshot(window_id, session_id, max_items, include_static_text)
        .await?;
    blocks.extend(snapshot_blocks(&snap, max_items));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn append_screenshot_blocks(
    engine: &Arc<DesktopEngine>,
    blocks: &mut Vec<Value>,
    monitor: u32,
    draw_grid: bool,
    window_id: Option<&str>,
    force_desktop: bool,
    session_id: Option<&str>,
    crop: Option<[f64; 4]>,
    if_changed: bool,
    max_dim: Option<u32>,
    quality: Option<u8>,
) -> anyhow::Result<()> {
    let shot = engine
        .screenshot(
            monitor,
            draw_grid,
            true,
            window_id,
            force_desktop,
            session_id,
            crop,
            if_changed,
            max_dim,
            quality,
        )
        .await?;
    let mut cached: Vec<Value> = Vec::new();
    if !shot.unchanged {
        if let Some(ref swid) = shot.window_id {
            cached = engine
                .cached_elements(session_id, 18)
                .await
                .into_iter()
                .filter_map(|e| serde_json::to_value(e).ok())
                .collect();
            if cached.is_empty() && swid.starts_with("cdp-") {
                if let Ok(cdp_elems) = engine
                    .get_window_elements(Some(swid.as_str()), session_id, 18)
                    .await
                {
                    cached = cdp_elems
                        .into_iter()
                        .filter_map(|e| serde_json::to_value(e).ok())
                        .collect();
                }
            }
        }
    }
    let shot_val = serde_json::to_value(&shot)?;
    blocks.extend(screenshot_blocks(&shot_val, &cached));
    Ok(())
}

async fn append_observation(
    engine: &Arc<DesktopEngine>,
    blocks: &mut Vec<Value>,
    obs: Observe,
    monitor: u32,
    window_id: Option<&str>,
    session_id: Option<&str>,
    roi_center: Option<(f64, f64)>,
) -> anyhow::Result<()> {
    match obs {
        Observe::None => Ok(()),
        Observe::Ax => append_ax_blocks(engine, blocks, window_id, session_id, 50, false).await,
        Observe::Roi => {
            let crop = roi_center.map(|(cx, cy)| roi_crop(cx, cy));
            append_screenshot_blocks(
                engine, blocks, monitor, true, window_id, false, session_id, crop, false, None,
                None,
            )
            .await
        }
        Observe::Image => {
            append_screenshot_blocks(
                engine, blocks, monitor, true, window_id, false, session_id, None, false, None,
                None,
            )
            .await
        }
    }
}

async fn effective_window_id(
    engine: &Arc<DesktopEngine>,
    window_id: Option<&str>,
    session_id: Option<&str>,
) -> Option<String> {
    match window_id {
        Some(w) => Some(w.to_string()),
        None => engine.bound_window_id(session_id).await,
    }
}

// ---------------------------------------------------------------------------------------------
// Tool dispatch (all 22 v4.0-parity tools)
// ---------------------------------------------------------------------------------------------

/// Execute a tool and return the MCP `CallToolResult` JSON (never panics on bad input).
pub async fn execute_tool(engine: &Arc<DesktopEngine>, name: &str, args: Args<'_>) -> Value {
    let started = Instant::now();
    let res = dispatch(engine, name, args).await;
    match res {
        Ok(v) => v,
        Err(err) => {
            if is_emergency_stop_error(&err) {
                mark_stop_triggered();
                return tool_error(format!("🛑 EMERGENCY STOP: {err}"));
            }
            eprintln!(
                "[agy-computer-use] Tool {name} error after {:.1}ms: {err:#}",
                started.elapsed().as_secs_f64() * 1000.0
            );
            tool_error(format!("Tool execution error: {err}"))
        }
    }
}

async fn dispatch(
    engine: &Arc<DesktopEngine>,
    name: &str,
    args: Args<'_>,
) -> anyhow::Result<Value> {
    let monitor = args.i64_or("monitor", 1).max(1) as u32;
    let window_id_owned = args.str_opt("window_id");
    let session_id_owned = args.str_opt("session_id");
    let wid = window_id_owned.as_deref();
    let sid = session_id_owned.as_deref();

    // --- Read-only / inspection / guide tools (exempt from emergency-stop cooldown) ---
    match name {
        "computer_screen_info" => {
            let info = engine.get_system_diagnostics().await;
            return Ok(tool_result(vec![text_block(json_pretty(&info))], false));
        }
        "computer_list_windows" => {
            let payload = json!({
                "session": engine.get_session_state(sid).await,
                "parallel_sessions": engine.list_sessions().await,
                "windows": engine.list_windows().await,
            });
            return Ok(tool_result(vec![text_block(json_pretty(&payload))], false));
        }
        "computer_sessions" => {
            let act = args.str_or("action", "list").to_ascii_lowercase();
            let res = if act == "close" {
                if let Some(s) = sid {
                    engine.close_session(s).await?
                } else {
                    json!({ "ok": true, "sessions": engine.list_sessions().await })
                }
            } else if act == "close_all" {
                engine.close_all_parallel_sessions().await?
            } else {
                json!({ "ok": true, "sessions": engine.list_sessions().await })
            };
            return Ok(tool_result(
                vec![text_block(json_pretty(&res))],
                !vok(&res),
            ));
        }
        "computer_tabs" => {
            let act = args.str_or("action", "list").to_ascii_lowercase();
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let res = match act.as_str() {
                "list" => json!({
                    "ok": true,
                    "tabs": engine.list_cdp_tabs(eff_wid.as_deref()).await,
                }),
                "new" => {
                    let target = args.str_or("target", "about:blank");
                    engine
                        .open_target(&target, Some(true), Some(false), sid, true, false)
                        .await?
                }
                "switch" => {
                    let target = args.str_or("target", "1");
                    engine
                        .switch_cdp_tab(eff_wid.as_deref(), &target, sid)
                        .await?
                }
                "close" => {
                    let close_wid = args.str_opt("target").or(eff_wid).unwrap_or_default();
                    engine.close_cdp_tab(&close_wid).await?
                }
                _ => json!({ "ok": false, "error": format!("Unknown tab action: {act}") }),
            };
            return Ok(tool_result(
                vec![text_block(json_pretty(&res))],
                !vok(&res),
            ));
        }
        "computer_annotate" => {
            let res = if args.bool_or("clear", false) {
                engine.clear_annotations().await?
            } else {
                let items = args.array("items");
                let duration_sec = args.f64_or("duration_sec", 6.0);
                let banner = args.text("banner").unwrap_or_default();
                engine
                    .annotate(items, wid, sid, duration_sec, &banner)
                    .await?
            };
            return Ok(tool_result(vec![text_block(json_text(&res))], false));
        }
        _ => {}
    }

    // --- Cooldown & active emergency-stop gate ---
    check_cooldown(engine)?;
    let mut blocks: Vec<Value> = Vec::new();

    match name {
        "computer_snapshot" => {
            let max_items = args.i64_or("max_items", 55).clamp(1, 500) as usize;
            let include_static_text = args.bool_or("include_static_text", false);
            append_ax_blocks(
                engine,
                &mut blocks,
                wid,
                sid,
                max_items,
                include_static_text,
            )
            .await?;
            return Ok(tool_result(blocks, false));
        }
        "computer_parallel" => {
            let tasks = args.array("tasks");
            let max_concurrency = args.i64_or("max_concurrency", 10).clamp(1, 16) as usize;
            let default_observe = args.str_or("default_observe", "ax");
            let mut res = engine
                .execute_parallel(tasks, max_concurrency, &default_observe)
                .await?;
            let mut inline_images: Vec<(String, String)> = Vec::new();
            if let Some(arr) = res.get_mut("results").and_then(Value::as_array_mut) {
                for item in arr.iter_mut() {
                    if let Some(obj) = item.as_object_mut() {
                        if let Some(img_val) = obj.remove("image_b64") {
                            if let Some(b64) = img_val.as_str().filter(|s| !s.is_empty()) {
                                let lane_lbl = obj
                                    .get("session_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("lane")
                                    .to_string();
                                inline_images.push((lane_lbl, b64.to_string()));
                            }
                        }
                    }
                }
            }
            let is_err = !vbool(&res, "ok");
            blocks.push(text_block(json_text(&res)));
            for (sid_lbl, img_b64) in inline_images {
                blocks.push(text_block(format!("[Lane {sid_lbl} screenshot]")));
                blocks.push(image_block(img_b64));
            }
            return Ok(tool_result(blocks, is_err));
        }
        "computer_open_silent" => {
            let target = args
                .str_opt("target")
                .ok_or_else(|| anyhow!("Missing required parameter: target"))?;
            let _ = engine.set_execution_mode("silent_window", sid).await?;
            let watch = args.bool_or("watch", false);
            let res = engine
                .open_target(
                    &target,
                    Some(true),
                    Some(watch),
                    sid,
                    args.bool_or("new_lane", false),
                    args.bool_or("isolated_profile", false),
                )
                .await?;
            let gate_note = match res.get("auth_gate") {
                Some(g) if vbool(g, "needed") => format!(
                    "\n[AUTH GATE DETECTED: {} — Call `computer_wait_for_user_auth` now to wait for completion.]",
                    vstr(g, "reason")
                ),
                _ => String::new(),
            };
            let mut lane = vstr(&res, "session_id");
            if lane.is_empty() {
                lane = "default".into();
            }
            let wid_out = res
                .get("window_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            blocks.push(text_block(format!(
                "Opened in {} (lane={}): target={}, bound_window_id={}{}",
                if watch {
                    "visible foreground"
                } else {
                    "silent background"
                },
                lane,
                vstr(&res, "target"),
                wid_out.as_deref().unwrap_or("None"),
                gate_note
            )));
            let obs = resolve_observe(args, true);
            if obs != Observe::None {
                let base = engine
                    .change_baseline(wid_out.as_deref(), sid, monitor)
                    .await;
                let _ = engine
                    .smart_settle(&base, wid_out.as_deref(), sid, monitor, 380.0)
                    .await;
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    wid_out.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_wait_for_user_auth" => {
            let reason = args.str_or(
                "reason",
                "请在弹出的窗口完成扫码登录或授权，完成后点灵动岛「我已完成」继续",
            );
            let title = args.str_or("title", "需要你完成登录 / 授权");
            let auto_pop = args.bool_or("auto_pop_window", true);
            let timeout_sec = args.f64_or("timeout_sec", 180.0);
            let res = engine
                .wait_for_user_auth(&reason, &title, auto_pop, timeout_sec, wid, sid)
                .await?;
            let ok = vbool(&res, "ok");
            blocks.push(text_block(json_text(&res)));
            if ok && args.bool_or("return_screenshot", true) {
                let res_wid = res
                    .get("window_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| window_id_owned.clone());
                append_screenshot_blocks(
                    engine,
                    &mut blocks,
                    monitor,
                    true,
                    res_wid.as_deref(),
                    false,
                    sid,
                    None,
                    false,
                    None,
                    None,
                )
                .await?;
            }
            return Ok(tool_result(blocks, !ok));
        }
        "computer_bind_window" => {
            let target_win = args
                .str_opt("target_window")
                .or_else(|| args.str_opt("window_id"))
                .or_else(|| args.str_opt("app_name"))
                .or_else(|| args.str_opt("app"))
                .or_else(|| args.str_opt("target"))
                .unwrap_or_default();
            if target_win.trim().is_empty() {
                return Ok(tool_error(
                    "Missing required parameter: target_window (pass window_id, app/title substring, or 'desktop' to unbind)",
                ));
            }
            let mode = args.str_or("execution_mode", "silent_window");
            if matches!(
                target_win.to_ascii_lowercase().as_str(),
                "desktop" | "none" | "0"
            ) {
                let _ = engine.unbind_window(sid).await?;
                let _ = engine.set_execution_mode("foreground_live", sid).await?;
                blocks.push(text_block(
                    "Unbound window -> switched to full-desktop foreground mode.",
                ));
            } else {
                let _ = engine.set_execution_mode(&mode, sid).await?;
                let res = engine.bind_window(Some(&target_win), sid).await?;
                if !vbool(&res, "ok") {
                    return Ok(tool_error(vstr(&res, "error")));
                }
                let mut lane = vstr(&res, "session_id");
                if lane.is_empty() {
                    lane = "default".into();
                }
                let bw_name = res
                    .get("bound_window")
                    .and_then(|bw| {
                        bw.get("display_name")
                            .or_else(|| bw.get("title"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("");
                blocks.push(text_block(format!(
                    "Bound lane={} -> window #{} ({})",
                    lane,
                    vstr(&res, "bound_window_id"),
                    bw_name
                )));
            }
            let obs = resolve_observe(args, true);
            append_observation(engine, &mut blocks, obs, monitor, None, sid, None).await?;
        }
        "computer_watch_window" => {
            let watch = args.bool_or("watch", false);
            let res = engine.set_watch_window(watch, wid, sid).await?;
            return Ok(tool_result(
                vec![text_block(json_text(&res))],
                !vbool(&res, "ok"),
            ));
        }
        "computer_run" => {
            let script = args
                .text("script")
                .ok_or_else(|| anyhow!("Missing required parameter: script"))?;
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = match args.str_opt("observe") {
                None => Observe::Ax,
                Some(ref s) if s.eq_ignore_ascii_case("auto") => {
                    if args.bool_or("return_screenshot", false) {
                        Observe::Image
                    } else {
                        Observe::Ax
                    }
                }
                Some(_) => resolve_observe(args, false),
            };
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let res = engine.run_script(&script, wid, sid, monitor).await?;
            let lane_lbl = sid.unwrap_or("default");
            if !vbool(&res, "ok") {
                return Ok(tool_error(vstr(&res, "error")));
            }
            blocks.push(text_block(format!(
                "RIL executed {} steps in {}ms (lane={}).",
                fmt_num(&res, "executed_count"),
                fmt_num(&res, "elapsed_ms"),
                lane_lbl
            )));
            if obs != Observe::None {
                let eff_after = effective_window_id(engine, wid, sid).await;
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_after.as_deref(), sid, monitor, 220.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_after.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_batch" => {
            let actions = args.array("actions");
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let res = engine.execute_batch(actions, monitor, wid, sid, 15).await?;
            if !vbool(&res, "ok") {
                return Ok(tool_error(vstr(&res, "error")));
            }
            blocks.push(text_block(format!(
                "Batch executed {} actions in {}ms.",
                fmt_num(&res, "executed_count"),
                fmt_num(&res, "elapsed_ms")
            )));
            if obs != Observe::None {
                let eff_after = effective_window_id(engine, wid, sid).await;
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_after.as_deref(), sid, monitor, 220.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_after.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_screenshot" => {
            let draw_grid = args.bool_or("draw_grid", true);
            let force_desktop = args.bool_or("force_desktop", false);
            let crop = args.crop("crop");
            let if_changed = args.bool_or("if_changed", false);
            let max_dim = args.i64_opt("max_dim").filter(|&v| v > 0).map(|v| v as u32);
            let quality = args
                .i64_opt("quality")
                .filter(|&v| v > 0)
                .map(|v| v.clamp(1, 100) as u8);
            append_screenshot_blocks(
                engine,
                &mut blocks,
                monitor,
                draw_grid,
                wid,
                force_desktop,
                sid,
                crop,
                if_changed,
                max_dim,
                quality,
            )
            .await?;
        }
        "computer_click" => {
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let target = args.str_opt("target");
            let elem_idx = args
                .i64_opt("element_index")
                .filter(|&v| v >= 0)
                .map(|v| v as usize);
            let button = args.str_or("button", "left");
            let clicks = args.i64_or("clicks", 1).max(1) as u32;
            let stealth = args.bool_or("stealth_focus", false);
            let res = engine
                .click(
                    args.f64_opt("x"),
                    args.f64_opt("y"),
                    &button,
                    clicks,
                    monitor,
                    wid,
                    elem_idx,
                    target.as_deref(),
                    sid,
                    stealth,
                )
                .await?;
            let tag = if vbool(&res, "silent") {
                "Silently clicked"
            } else {
                "Clicked"
            };
            let method = vstr(&res, "method");
            let via = if method.is_empty() {
                String::new()
            } else {
                format!(" via {method}")
            };
            let win_warn = window_change_warning(&res);
            blocks.push(text_block(format!(
                "{tag} ({}, {}){via} [{} x{}] in {}ms{win_warn}",
                fmt_num(&res, "x"),
                fmt_num(&res, "y"),
                vstr(&res, "button"),
                fmt_num(&res, "clicks"),
                fmt_num(&res, "elapsed_ms")
            )));
            if obs != Observe::None {
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_wid.as_deref(), sid, monitor, 220.0)
                        .await;
                }
                let roi = Some((vnum(&res, "x"), vnum(&res, "y")));
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_wid.as_deref(),
                    sid,
                    roi,
                )
                .await?;
            }
        }
        "computer_type" => {
            let text = args
                .text("text")
                .ok_or_else(|| anyhow!("Missing required parameter: text"))?;
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let target = args.str_opt("target");
            let elem_idx = args
                .i64_opt("element_index")
                .filter(|&v| v >= 0)
                .map(|v| v as usize);
            let res = engine
                .type_text(
                    &text,
                    args.f64_opt("x"),
                    args.f64_opt("y"),
                    args.bool_or("clear_first", false),
                    args.bool_or("press_enter", false),
                    monitor,
                    wid,
                    elem_idx,
                    target.as_deref(),
                    sid,
                    args.bool_or("stealth_focus", false),
                )
                .await?;
            let tag = if vbool(&res, "silent") {
                "Silently typed"
            } else {
                "Typed"
            };
            let win_warn = window_change_warning(&res);
            blocks.push(text_block(format!(
                "{tag} {} chars (enter={}) in {}ms{win_warn}",
                fmt_num(&res, "typed_length"),
                vbool(&res, "press_enter"),
                fmt_num(&res, "elapsed_ms")
            )));
            if obs != Observe::None {
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_wid.as_deref(), sid, monitor, 220.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_wid.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_key" => {
            let keys = args
                .str_opt("keys")
                .ok_or_else(|| anyhow!("Missing required parameter: keys"))?;
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let res = engine
                .press_key(&keys, wid, sid, args.bool_or("stealth_focus", false))
                .await?;
            let win_warn = window_change_warning(&res);
            blocks.push(text_block(format!(
                "Pressed key: {} (silent={}){win_warn}",
                vstr(&res, "keys"),
                vbool(&res, "silent")
            )));
            if obs != Observe::None {
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_wid.as_deref(), sid, monitor, 200.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_wid.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_scroll" => {
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let direction = args.str_or("direction", "down");
            let ticks = args.i64_or("ticks", 5) as i32;
            let res = engine
                .scroll(
                    &direction,
                    ticks,
                    args.f64_opt("x"),
                    args.f64_opt("y"),
                    monitor,
                    wid,
                    sid,
                )
                .await?;
            blocks.push(text_block(format!(
                "Scrolled {} ({} ticks, silent={})",
                vstr(&res, "direction"),
                fmt_num(&res, "ticks"),
                vbool(&res, "silent")
            )));
            if obs != Observe::None {
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_wid.as_deref(), sid, monitor, 200.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_wid.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_drag" => {
            let start_x = args
                .f64_opt("start_x")
                .ok_or_else(|| anyhow!("Missing required parameter: start_x"))?;
            let start_y = args
                .f64_opt("start_y")
                .ok_or_else(|| anyhow!("Missing required parameter: start_y"))?;
            let end_x = args
                .f64_opt("end_x")
                .ok_or_else(|| anyhow!("Missing required parameter: end_x"))?;
            let end_y = args
                .f64_opt("end_y")
                .ok_or_else(|| anyhow!("Missing required parameter: end_y"))?;
            let eff_wid = effective_window_id(engine, wid, sid).await;
            let obs = resolve_observe(args, true);
            let base = if obs != Observe::None {
                Some(
                    engine
                        .change_baseline(eff_wid.as_deref(), sid, monitor)
                        .await,
                )
            } else {
                None
            };
            let res = engine
                .drag(start_x, start_y, end_x, end_y, monitor, wid, sid)
                .await?;
            blocks.push(text_block(format!(
                "Dragged to ({}, {})",
                fmt_num(&res, "end_x"),
                fmt_num(&res, "end_y")
            )));
            if obs != Observe::None {
                if let Some(ref b) = base {
                    let _ = engine
                        .smart_settle(b, eff_wid.as_deref(), sid, monitor, 220.0)
                        .await;
                }
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    eff_wid.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_move" => {
            let x = args
                .f64_opt("x")
                .ok_or_else(|| anyhow!("Missing required parameter: x"))?;
            let y = args
                .f64_opt("y")
                .ok_or_else(|| anyhow!("Missing required parameter: y"))?;
            let res = engine.move_cursor(x, y, monitor, wid, sid).await?;
            blocks.push(text_block(format!(
                "Moved cursor to ({}, {})",
                fmt_num(&res, "x"),
                fmt_num(&res, "y")
            )));
            if args.bool_or("return_screenshot", false) {
                append_screenshot_blocks(
                    engine,
                    &mut blocks,
                    monitor,
                    true,
                    wid,
                    false,
                    sid,
                    None,
                    false,
                    None,
                    None,
                )
                .await?;
            }
        }
        "computer_open" => {
            let target = args
                .str_opt("target")
                .ok_or_else(|| anyhow!("Missing required parameter: target"))?;
            let res = engine
                .open_target(
                    &target,
                    Some(args.bool_or("silent", true)),
                    Some(args.bool_or("watch", false)),
                    sid,
                    args.bool_or("new_lane", false),
                    false,
                )
                .await?;
            let wid_out = res
                .get("window_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            blocks.push(text_block(format!(
                "Opened target: {} (silent={}, window_id={})",
                vstr(&res, "target"),
                vbool(&res, "silent"),
                wid_out.as_deref().unwrap_or("None")
            )));
            let obs = resolve_observe(args, true);
            if obs != Observe::None {
                let base = engine
                    .change_baseline(wid_out.as_deref(), sid, monitor)
                    .await;
                let _ = engine
                    .smart_settle(&base, wid_out.as_deref(), sid, monitor, 420.0)
                    .await;
                append_observation(
                    engine,
                    &mut blocks,
                    obs,
                    monitor,
                    wid_out.as_deref(),
                    sid,
                    None,
                )
                .await?;
            }
        }
        "computer_wait" => {
            let eff_wid = effective_window_id(engine, wid, sid).await;
            if let (Some(wait_for), Some(w)) = (args.str_opt("wait_for"), eff_wid.as_deref()) {
                let timeout_ms = args.f64_or("timeout_ms", 2500.0);
                let wr = engine
                    .wait_for_text(&wait_for, timeout_ms, Some(w), sid)
                    .await?;
                blocks.push(text_block(format!(
                    "wait_for '{}': found={} in {}ms",
                    wait_for,
                    vbool(&wr, "found"),
                    fmt_num(&wr, "elapsed_ms")
                )));
            } else if args.bool_or("wait_change", false) {
                let timeout_ms = args.f64_or("timeout_ms", 2500.0);
                let base = engine
                    .change_baseline(eff_wid.as_deref(), sid, monitor)
                    .await;
                let cr = engine
                    .smart_settle(&base, eff_wid.as_deref(), sid, monitor, timeout_ms)
                    .await;
                blocks.push(text_block(format!(
                    "wait_change: changed={} in {:.1}ms",
                    cr.changed, cr.elapsed_ms
                )));
            } else {
                let secs = args.f64_or("seconds", 0.4).clamp(0.02, 15.0);
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                blocks.push(text_block(format!("Waited {:.2}s", secs)));
            }
            let obs = resolve_observe(args, true);
            append_observation(
                engine,
                &mut blocks,
                obs,
                monitor,
                eff_wid.as_deref(),
                sid,
                None,
            )
            .await?;
        }
        other => {
            return Ok(tool_error(format!("Unknown tool: {other}")));
        }
    }

    Ok(tool_result(blocks, false))
}

// ---------------------------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformBackend;
    use crate::types::{
        CaptureOptions, CaptureResult, ChangeBaseline, ChangeResult, MonitorGeometry,
        SemanticActResult, SnapshotResult, UiElementInfo, WindowInfo,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct MockMcpBackend {
        delay_ms: u64,
        capture_calls: AtomicUsize,
    }

    impl MockMcpBackend {
        fn new(delay_ms: u64) -> Self {
            Self {
                delay_ms,
                capture_calls: AtomicUsize::new(0),
            }
        }

        fn sample_window() -> WindowInfo {
            WindowInfo {
                window_id: "win-101".into(),
                pid: 4242,
                app: "MockApp".into(),
                title: "Mock Workspace".into(),
                left: 0,
                top: 0,
                width: 1280,
                height: 800,
                is_foreground: false,
                is_minimized: false,
            }
        }
    }

    impl PlatformBackend for MockMcpBackend {
        fn name(&self) -> &'static str {
            "mock-mcp"
        }

        fn list_windows(&self) -> Vec<WindowInfo> {
            vec![Self::sample_window()]
        }

        fn get_window(&self, window_id: &str) -> Option<WindowInfo> {
            (window_id == "win-101").then(Self::sample_window)
        }

        fn set_visibility(&self, _window_id: &str, _watch: bool) -> bool {
            true
        }

        fn warm_stream(&self, _window_id: Option<&str>, _monitor: u32) -> bool {
            true
        }

        fn capture(&self, opts: &CaptureOptions) -> anyhow::Result<CaptureResult> {
            if self.delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(self.delay_ms));
            }
            let n = self.capture_calls.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            let hash = "hash-static-01".to_string();
            let unchanged = opts
                .if_changed_since_hash
                .as_deref()
                .map(|h| h == hash)
                .unwrap_or(false);
            Ok(CaptureResult {
                jpeg_base64: if unchanged {
                    String::new()
                } else {
                    "AAAA".to_string()
                },
                image_width: if opts.crop.is_some() { 440 } else { 1280 },
                image_height: if opts.crop.is_some() { 440 } else { 800 },
                logical_width: 1280,
                logical_height: 800,
                monitor_index: opts.monitor,
                cursor_norm_x: opts.cursor_x,
                cursor_norm_y: opts.cursor_y,
                timestamp: n as f64,
                execution_mode: "silent_window".into(),
                window_id: opts.window_id.clone(),
                window_title: "Mock Workspace".into(),
                auth_gate: None,
                frame_hash: hash,
                unchanged,
                capture_ms: 2.5,
                source: "mock_sck".into(),
                session_id: String::new(),
            })
        }

        fn frame_sig(&self, _window_id: Option<&str>, _monitor: u32) -> Option<ChangeBaseline> {
            Some(ChangeBaseline {
                frame_hash: "base-0".into(),
                tiles: vec![1; 144],
                dom_hash: String::new(),
                load_ts: 0.0,
                timestamp: 1.0,
            })
        }

        fn wait_change(
            &self,
            _window_id: Option<&str>,
            _monitor: u32,
            _baseline: &ChangeBaseline,
            _timeout_ms: f64,
            _settle_ms: f64,
        ) -> ChangeResult {
            ChangeResult {
                changed: true,
                frame_hash: "base-1".into(),
                dom_hash: String::new(),
                diff_pct: 12.5,
                elapsed_ms: 4.2,
                source: "mock".into(),
            }
        }

        fn ax_snapshot(
            &self,
            window_id: &str,
            _max_items: usize,
            _include_static_text: bool,
        ) -> SnapshotResult {
            SnapshotResult {
                ok: true,
                source: "mock_ax".into(),
                session_id: String::new(),
                window_id: Some(window_id.into()),
                app: "MockApp".into(),
                title: "Mock Workspace".into(),
                url: String::new(),
                dom_hash: String::new(),
                frame_hash: "snap-1".into(),
                focused_ref: Some("e1".into()),
                auth_gate: None,
                elements: vec![UiElementInfo {
                    index: 1,
                    ref_id: "e1".into(),
                    role: "button".into(),
                    name: "发送".into(),
                    value: String::new(),
                    x: 510,
                    y: 145,
                    width: 80,
                    height: 32,
                    actions: vec!["AXPress".into()],
                    focused: true,
                    source: "mock_ax".into(),
                }],
                elapsed_ms: 3.1,
                ocr_used: false,
                ocr_cached: false,
                error: None,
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
            stealth: bool,
        ) -> SemanticActResult {
            SemanticActResult {
                ok: true,
                mode: "mock_ax".into(),
                action: action.into(),
                matched_ref: ref_str.map(str::to_string).or_else(|| Some("e1".into())),
                matched_name: query.map(str::to_string).or_else(|| Some("发送".into())),
                matched_role: Some("button".into()),
                x: Some(510),
                y: Some(145),
                stealth_used: stealth,
                elapsed_ms: 1.8,
                error: None,
                detail: None,
            }
        }

        fn silent_click(
            &self,
            _window_id: &str,
            nx: f64,
            ny: f64,
            button: &str,
            clicks: u32,
            _stealth: bool,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true, "x": nx, "y": ny, "button": button, "clicks": clicks }))
        }

        fn silent_move(&self, _window_id: &str, nx: f64, ny: f64) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true, "x": nx, "y": ny }))
        }

        fn silent_scroll(
            &self,
            _window_id: &str,
            direction: &str,
            ticks: i32,
            _nx: f64,
            _ny: f64,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true, "direction": direction, "ticks": ticks }))
        }

        fn silent_drag(
            &self,
            _window_id: &str,
            _sx: f64,
            _sy: f64,
            ex: f64,
            ey: f64,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true, "end_x": ex, "end_y": ey }))
        }

        fn silent_key(
            &self,
            _window_id: &str,
            keys: &str,
            _nx: f64,
            _ny: f64,
            _stealth: bool,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true, "keys": keys }))
        }

        fn silent_type(
            &self,
            _window_id: &str,
            text: &str,
            _nx: Option<f64>,
            _ny: Option<f64>,
            _clear_first: bool,
            press_enter: bool,
            _stealth: bool,
        ) -> anyhow::Result<Value> {
            Ok(json!({
                "ok": true,
                "typed_length": text.chars().count(),
                "press_enter": press_enter,
            }))
        }

        fn list_monitors(&self) -> Vec<MonitorGeometry> {
            vec![MonitorGeometry {
                index: 1,
                left: 0,
                top: 0,
                width: 2560,
                height: 1600,
                logical_left: 0.0,
                logical_top: 0.0,
                logical_width: 1280.0,
                logical_height: 800.0,
                scale_x: 2.0,
                scale_y: 2.0,
            }]
        }

        fn cursor_pos(&self) -> (i32, i32) {
            (640, 400)
        }

        fn fg_click(&self, _x: f64, _y: f64, _button: &str, _clicks: u32) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true }))
        }

        fn fg_move(&self, _x: f64, _y: f64) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true }))
        }

        fn fg_scroll(
            &self,
            _x: f64,
            _y: f64,
            _direction: &str,
            _ticks: i32,
        ) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true }))
        }

        fn fg_drag(&self, _sx: f64, _sy: f64, _ex: f64, _ey: f64) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true }))
        }

        fn fg_key(&self, _keys: &str) -> anyhow::Result<Value> {
            Ok(json!({ "ok": true }))
        }

        fn fg_type(
            &self,
            _text: &str,
            _clear_first: bool,
            _press_enter: bool,
        ) -> anyhow::Result<Value> {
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

    fn mock_engine(delay_ms: u64) -> Arc<DesktopEngine> {
        std::env::set_var("AGY_DISABLE_HUD", "1");
        Arc::new(DesktopEngine::new(Arc::new(MockMcpBackend::new(delay_ms))))
    }

    #[test]
    fn exposes_exact_22_v4_tools_and_v5_metadata() {
        let names = tool_names();
        assert_eq!(names.len(), 22);
        let expected = [
            "computer_open_silent",
            "computer_snapshot",
            "computer_run",
            "computer_parallel",
            "computer_annotate",
            "computer_wait_for_user_auth",
            "computer_list_windows",
            "computer_bind_window",
            "computer_watch_window",
            "computer_sessions",
            "computer_tabs",
            "computer_batch",
            "computer_screenshot",
            "computer_click",
            "computer_type",
            "computer_key",
            "computer_scroll",
            "computer_drag",
            "computer_move",
            "computer_open",
            "computer_wait",
            "computer_screen_info",
        ];
        assert_eq!(names, expected);

        let init = initialize_result(&json!({"protocolVersion": "2026-07-28"}));
        assert_eq!(init["protocolVersion"], "2026-07-28");
        assert_eq!(init["serverInfo"]["name"], "agy-computer-use");
        assert_eq!(init["serverInfo"]["version"], "5.0.0");

        let fallback = initialize_result(&json!({"protocolVersion": "1999-01-01"}));
        assert_eq!(fallback["protocolVersion"], DEFAULT_PROTOCOL_VERSION);

        let decorated = decorate_modern_result(
            json!({"tools": []}),
            &json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}),
        );
        assert_eq!(decorated["resultType"], "complete");
        assert_eq!(
            decorated["_meta"]["io.modelcontextprotocol/serverInfo"]["version"],
            "5.0.0"
        );
    }

    #[test]
    fn resolve_observe_modes_and_roi_crop() {
        let m_ax = json!({"observe": "ax"}).as_object().unwrap().clone();
        assert_eq!(resolve_observe(Args(&m_ax), true), Observe::Ax);

        let m_roi = json!({"observe": "roi"}).as_object().unwrap().clone();
        assert_eq!(resolve_observe(Args(&m_roi), true), Observe::Roi);

        let m_none = json!({"observe": "none"}).as_object().unwrap().clone();
        assert_eq!(resolve_observe(Args(&m_none), true), Observe::None);

        let m_auto_off = json!({"observe": "auto", "return_screenshot": false})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(resolve_observe(Args(&m_auto_off), true), Observe::None);

        assert_eq!(roi_crop(50.0, 950.0), [0.0, 730.0, 270.0, 1000.0]);
    }

    #[tokio::test]
    async fn end_to_end_concurrent_stdio_12_parallel_calls() {
        let engine = mock_engine(60);
        let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);

        let server = tokio::spawn(run_mcp_io(engine, BufReader::new(server_rx), server_tx));

        // Send initialize + tools/list + 12 concurrent screenshot tool calls (60ms each).
        // If executed sequentially they would take >= 720ms; concurrently they complete well under 400ms.
        let mut payload = String::new();
        payload.push_str(
            &json!({
                "jsonrpc": "2.0",
                "id": "init",
                "method": "initialize",
                "params": {"protocolVersion": "2026-07-28"}
            })
            .to_string(),
        );
        payload.push('\n');
        payload.push_str(
            &json!({
                "jsonrpc": "2.0",
                "id": "list",
                "method": "tools/list",
                "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
            })
            .to_string(),
        );
        payload.push('\n');
        for i in 1..=12 {
            payload.push_str(
                &json!({
                    "jsonrpc": "2.0",
                    "id": i,
                    "method": "tools/call",
                    "params": {
                        "name": "computer_screenshot",
                        "arguments": {"session_id": format!("lane-{i}"), "window_id": "win-101"},
                        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}
                    }
                })
                .to_string(),
            );
            payload.push('\n');
        }

        let t0 = Instant::now();
        client_tx.write_all(payload.as_bytes()).await.unwrap();
        drop(client_tx); // Close client stdin so server drains inflight and exits.

        let mut reader = BufReader::new(client_rx).lines();
        let mut seen_ids = HashSet::new();
        while let Some(line) = reader.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            let id_str = v["id"].to_string();
            seen_ids.insert(id_str);
            if v["id"] == "list" {
                assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 22);
                assert_eq!(v["result"]["resultType"], "complete");
            } else if v["id"].is_i64() {
                assert_eq!(v["result"]["isError"], false);
                assert_eq!(v["result"]["resultType"], "complete");
                let content = v["result"]["content"].as_array().unwrap();
                assert_eq!(content.len(), 2);
                assert_eq!(content[1]["type"], "image");
                assert_eq!(content[1]["data"], "AAAA");
            }
        }
        let elapsed = t0.elapsed();
        server.await.unwrap().unwrap();

        assert_eq!(seen_ids.len(), 14);
        assert!(
            elapsed < Duration::from_millis(450),
            "12 concurrent 60ms calls took {:?} — expected true async concurrency!",
            elapsed
        );
    }

    #[tokio::test]
    async fn bind_click_roi_and_snapshot_flow() {
        let engine = mock_engine(0);
        // Bind window with observe="ax"
        let bind_args = json!({"target_window": "Mock", "observe": "ax"})
            .as_object()
            .unwrap()
            .clone();
        let r_bind = execute_tool(&engine, "computer_bind_window", Args(&bind_args)).await;
        assert_eq!(r_bind["isError"], false);
        assert!(r_bind["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("win-101"));
        assert!(r_bind["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("[e1*]button:'发送'"));

        // Semantic click with observe="roi"
        let click_args = json!({"target": "@e1", "observe": "roi"})
            .as_object()
            .unwrap()
            .clone();
        let r_click = execute_tool(&engine, "computer_click", Args(&click_args)).await;
        assert_eq!(r_click["isError"], false);
        let blocks = r_click["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert!(blocks[1]["text"].as_str().unwrap().contains("image=440x440"));
        assert_eq!(blocks[2]["type"], "image");
    }

    #[tokio::test]
    async fn full_tool_surface_parallel_ril_if_changed_and_emergency_stop() {
        let engine = mock_engine(0);

        // 1. computer_screen_info & computer_list_windows
        let empty = Map::new();
        let r_info = execute_tool(&engine, "computer_screen_info", Args(&empty)).await;
        assert_eq!(r_info["isError"], false);
        let r_list = execute_tool(&engine, "computer_list_windows", Args(&empty)).await;
        assert_eq!(r_list["isError"], false);
        assert!(r_list["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("win-101"));

        // 2. computer_screenshot with if_changed=true (1st returns image, 2nd skips with UNCHANGED)
        let shot_args = json!({"window_id": "win-101", "if_changed": true})
            .as_object()
            .unwrap()
            .clone();
        let s1 = execute_tool(&engine, "computer_screenshot", Args(&shot_args)).await;
        assert_eq!(s1["isError"], false);
        assert_eq!(s1["content"].as_array().unwrap().len(), 2);
        let s2 = execute_tool(&engine, "computer_screenshot", Args(&shot_args)).await;
        assert_eq!(s2["isError"], false);
        assert_eq!(s2["content"].as_array().unwrap().len(), 1);
        assert!(s2["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[UNCHANGED"));

        // 3. computer_run (RIL), computer_type, computer_key, computer_scroll, computer_drag, computer_move
        let bind_args = json!({"target_window": "Mock", "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            execute_tool(&engine, "computer_bind_window", Args(&bind_args)).await["isError"],
            false
        );

        let run_args = json!({"script": "click @e1; scroll down 3", "observe": "ax"})
            .as_object()
            .unwrap()
            .clone();
        let r_run = execute_tool(&engine, "computer_run", Args(&run_args)).await;
        assert_eq!(r_run["isError"], false);
        assert!(r_run["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("RIL executed 2 steps"));

        let type_args = json!({"text": "你好世界", "press_enter": true, "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        let r_type = execute_tool(&engine, "computer_type", Args(&type_args)).await;
        assert_eq!(r_type["isError"], false);
        assert!(r_type["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("4 chars"));

        let key_args = json!({"keys": "cmd+l", "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            execute_tool(&engine, "computer_key", Args(&key_args)).await["isError"],
            false
        );

        let scroll_args = json!({"direction": "down", "ticks": 4, "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            execute_tool(&engine, "computer_scroll", Args(&scroll_args)).await["isError"],
            false
        );

        let drag_args = json!({"start_x": 100, "start_y": 200, "end_x": 400, "end_y": 500, "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            execute_tool(&engine, "computer_drag", Args(&drag_args)).await["isError"],
            false
        );

        let move_args = json!({"x": 300, "y": 400, "return_screenshot": true})
            .as_object()
            .unwrap()
            .clone();
        let r_move = execute_tool(&engine, "computer_move", Args(&move_args)).await;
        assert_eq!(r_move["isError"], false);
        assert_eq!(r_move["content"].as_array().unwrap().len(), 3);

        // 4. computer_parallel with image extraction
        let par_args = json!({
            "tasks": [
                {"session_id": "p1", "bind": "Mock", "observe": "image"},
                {"session_id": "p2", "bind": "Mock", "observe": "ax"}
            ],
            "max_concurrency": 4
        })
        .as_object()
        .unwrap()
        .clone();
        let r_par = execute_tool(&engine, "computer_parallel", Args(&par_args)).await;
        assert_eq!(r_par["isError"], false);
        let par_blocks = r_par["content"].as_array().unwrap();
        // Text JSON + "[Lane p1 screenshot]" + image block
        assert_eq!(par_blocks.len(), 3);
        assert_eq!(par_blocks[2]["type"], "image");
        assert!(!par_blocks[0]["text"]
            .as_str()
            .unwrap()
            .contains("image_b64"));

        // 5. computer_wait (wait_for & wait_change), computer_annotate, computer_sessions, computer_tabs, computer_watch_window
        let wf_args = json!({"wait_for": "发送", "timeout_ms": 500, "observe": "none"})
            .as_object()
            .unwrap()
            .clone();
        let r_wf = execute_tool(&engine, "computer_wait", Args(&wf_args)).await;
        assert_eq!(r_wf["isError"], false);
        assert!(r_wf["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("found=true"));

        let ann_args = json!({"items": [{"x": 500, "y": 500, "label": "点这里"}]})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            execute_tool(&engine, "computer_annotate", Args(&ann_args)).await["isError"],
            false
        );
        let watch_args = json!({"watch": false}).as_object().unwrap().clone();
        assert_eq!(
            execute_tool(&engine, "computer_watch_window", Args(&watch_args)).await["isError"],
            false
        );
        let sess_args = json!({"action": "close_all"}).as_object().unwrap().clone();
        assert_eq!(
            execute_tool(&engine, "computer_sessions", Args(&sess_args)).await["isError"],
            false
        );
        let tab_args = json!({"action": "list"}).as_object().unwrap().clone();
        assert_eq!(
            execute_tool(&engine, "computer_tabs", Args(&tab_args)).await["isError"],
            false
        );

        // 6. Unknown tool returns isError=true
        let r_unk = execute_tool(&engine, "computer_nonexistent", Args(&empty)).await;
        assert_eq!(r_unk["isError"], true);

        // 7. Emergency stop blocks mutations while read-only tools remain accessible
        STOP_TRIGGERED_AT_MS.store(0, Ordering::SeqCst);
        engine.trigger_emergency_stop("Double-Esc test");
        let r_blocked = execute_tool(&engine, "computer_click", Args(&empty)).await;
        assert_eq!(r_blocked["isError"], true);
        assert!(r_blocked["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("EMERGENCY STOP"));
        // Read-only tool still works during emergency stop
        let r_diag = execute_tool(&engine, "computer_screen_info", Args(&empty)).await;
        assert_eq!(r_diag["isError"], false);

        engine.reset_emergency_stop();
        STOP_TRIGGERED_AT_MS.store(0, Ordering::SeqCst);
    }
}
