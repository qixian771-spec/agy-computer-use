//! Pure Rust Async Pipelined Multi-Lane Chrome/Edge DevTools Protocol (CDP) v5.0 Engine.
//!
//! Features:
//! 1. Zero heavy HTTP deps: tiny built-in async HTTP/1.1 client over `tokio::net::TcpStream`
//!    (`TCP_NODELAY`) for localhost `/json/list`, `/json/new?<url>` (PUT then GET),
//!    `/json/activate/<id>`, and `/json/close/<id>`.
//! 2. Background WebSocket reader task (`tokio::spawn`) multiplexing responses by request `id`
//!    via `oneshot::Sender` AND handling async CDP events (`Page.frameResized` invalidates
//!    cached viewport; `Page.loadEventFired` / `Page.frameNavigated` / `Page.domContentEventFired`
//!    updates `last_load_ts` and invalidates cached DOM probe).
//! 3. True command pipelining (`call_pipeline`): feeds N WebSocket frames and flushes ONCE so
//!    `mouseMoved + mousePressed + mouseReleased` (or drag / type) execute in a single RTT burst!
//! 4. Single-shot combined JS DOM probe (`probe_page_state`): url, title, dom_hash, focused_ref,
//!    viewport, screen_metrics, auth_gate, and `@e1..@eN` interactive elements in ONE ~4ms call.
//! 5. Semantic fast-lane (`resolve_semantic_element`, `click_semantic`, `type_semantic`),
//!    zero-reencode raw JPEG screenshot (`capture_screenshot_raw`), `capture_screenshot_bytes`,
//!    smart change-gated settles (`wait_for_dom_change`, `wait_for_text`), and multi-lane
//!    target helpers (`create_target`, `list_targets`, `activate_target`, `close_target`,
//!    `allocate_free_port`, `find_browser_binary`).

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Cursor;
use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};

use crate::types::{now_unix_secs, AuthGate, ChangeResult, SemanticActResult, UiElementInfo};

type WsStream = WebSocketStream<TcpStream>;
type WsSink = SplitSink<WsStream, Message>;
type PendingMap = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const COMBINED_PROBE_JS: &str = r#"
((maxItems) => {
  const vw = Math.max(1, window.innerWidth || document.documentElement.clientWidth || 1280);
  const vh = Math.max(1, window.innerHeight || document.documentElement.clientHeight || 800);
  const href = location.href || '';
  const host = (location.hostname || '').toLowerCase();
  const path = (location.pathname || '').toLowerCase();
  const title = (document.title || '').trim();

  const isVisible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 10 || r.height < 10 || r.bottom < 0 || r.top > vh || r.right < 0 || r.left > vw) return false;
    const st = window.getComputedStyle(el);
    return st.display !== 'none' && st.visibility !== 'hidden' && Number(st.opacity) > 0.05;
  };

  // 1. Auth / CAPTCHA Gate detection
  let authGate = { needed: false, kind: '', title: '', reason: '', url: href };
  const captchaNodes = document.querySelectorAll(
    'iframe[src*="recaptcha"], iframe[src*="hcaptcha"], iframe[src*="turnstile"], ' +
    'iframe[src*="challenges.cloudflare"], [class*="secsdk-captcha"], [class*="secsdk_captcha"], ' +
    '[class*="geetest"], [class*="bili-verify"], [id*="captcha"], [class*="captcha-container"]'
  );
  for (const n of captchaNodes) {
    if (isVisible(n)) {
      authGate = {
        needed: true,
        kind: 'captcha',
        title: '遇到安全验证 · 请手动完成',
        reason: `当前页面 (${host || title}) 弹出人机安全校验，请在窗口完成后点「我已完成」`,
        url: href
      };
      break;
    }
  }
  if (!authGate.needed) {
    const authHost = /^(passport\.|sso\.|login\.|auth\.|accounts\.google\.com|id\.)/.test(host);
    const authPath = /(\/login|\/signin|\/sign-in|\/oauth\/authorize|\/passport|\/sso|\/auth\/login)/.test(path);
    if (authHost || authPath) {
      authGate = {
        needed: true,
        kind: 'login',
        title: `需要登录授权 · ${host || '当前网站'}`,
        reason: `已跳转到登录/授权页 (${title || host})，扫码或登录后将自动切回后台继续`,
        url: href
      };
    }
  }
  if (!authGate.needed) {
    const pwdInputs = document.querySelectorAll('input[type="password"]');
    for (const p of pwdInputs) {
      if (isVisible(p)) {
        authGate = {
          needed: true,
          kind: 'login',
          title: `需要登录账号 · ${host || '当前网站'}`,
          reason: '检测到账号密码登录框，请在弹出窗口完成登录授权',
          url: href
        };
        break;
      }
    }
  }
  if (!authGate.needed) {
    const modalSelectors = [
      '[role="dialog"]', '[aria-modal="true"]', '[class*="login-modal"]',
      '[class*="login-container"]', '[class*="qrcode-login"]', '[class*="bili-mini-mask"]',
      '[class*="reds-modal"]', '[class*="passport-login"]', '[class*="auth-modal"]'
    ];
    for (const m of document.querySelectorAll(modalSelectors.join(','))) {
      if (!isVisible(m)) continue;
      const r = m.getBoundingClientRect();
      if (r.width < 220 || r.height < 160) continue;
      const txt = (m.innerText || '').slice(0, 400);
      if (/(扫码登录|请先登录|请登录|账号登录|短信登录|获取验证码|微信登录|Sign in|Log in|Verify you are human)/i.test(txt)) {
        const isCap = /(安全验证|拖动滑块|Verify you are human)/i.test(txt);
        authGate = {
          needed: true,
          kind: isCap ? 'captcha' : 'login',
          title: isCap ? '遇到安全验证 · 请手动完成' : `需要扫码 / 登录 · ${host || '当前网站'}`,
          reason: isCap
            ? '页面弹出安全验证，请手动完成后点灵动岛「我已完成」'
            : '页面弹出登录弹窗，扫码或登录完成后会自动切回后台继续',
          url: href
        };
        break;
      }
    }
  }

  // 2. Interactive DOM controls (@e1..@eN)
  const nodes = Array.from(document.querySelectorAll(
    'input, textarea, button, a[href], select, [role="button"], [role="searchbox"], ' +
    '[role="tab"], [role="menuitem"], [role="link"], [contenteditable="true"]'
  ));
  const elements = [];
  const activeEl = document.activeElement;
  let focusedRef = '';
  let hashAcc = href + '|' + title + '|' + Math.round(window.scrollY);

  for (const el of nodes) {
    if (elements.length >= maxItems) break;
    if (!isVisible(el)) continue;
    const r = el.getBoundingClientRect();
    const label = (
      el.getAttribute('aria-label') ||
      el.getAttribute('placeholder') ||
      el.innerText ||
      el.value ||
      el.getAttribute('title') ||
      ''
    ).replace(/\s+/g, ' ').trim().slice(0, 52);
    const tag = el.tagName.toLowerCase();
    const roleAttr = (el.getAttribute('role') || '').toLowerCase();
    const role = roleAttr || (tag === 'a' ? 'link' : tag);
    const val = (tag === 'input' || tag === 'textarea' || tag === 'select')
      ? String(el.value || '').slice(0, 40)
      : '';
    if (!label && tag !== 'input' && tag !== 'textarea') continue;
    const cx = Math.round(((r.left + r.width / 2) / vw) * 1000);
    const cy = Math.round(((r.top + r.height / 2) / vh) * 1000);
    if (cx < 0 || cx > 1000 || cy < 0 || cy > 1000) continue;

    const idx = elements.length + 1;
    const ref = 'e' + idx;
    const focused = (el === activeEl);
    if (focused) focusedRef = ref;
    elements.push({
      index: idx,
      ref,
      role,
      name: label,
      value: val !== label ? val : '',
      x: cx,
      y: cy,
      width: Math.round(r.width),
      height: Math.round(r.height),
      focused,
      source: 'cdp_dom'
    });
    hashAcc += `|${role}:${label}:${cx>>4},${cy>>4}`;
  }

  // Fast FNV-1a string hash
  let h = 2166136261;
  for (let i = 0; i < hashAcc.length; i++) {
    h ^= hashAcc.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const domHash = (h >>> 0).toString(16).padStart(8, '0');

  return {
    url: href,
    title,
    dom_hash: domHash,
    focused_ref: focusedRef,
    viewport: { w: vw, h: vh },
    screen_metrics: {
      sx: Number(window.screenX || 0),
      sy: Number(window.screenY || 0),
      ow: Number(window.outerWidth || vw),
      oh: Number(window.outerHeight || vh),
      iw: vw,
      ih: vh,
      inset_top: Math.max(0, Number(window.outerHeight || vh) - vh)
    },
    auth_gate: authGate,
    elements
  };
})
"#;

/// Metadata returned by Chromium's `/json/list` and `/json/new` endpoints.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CdpTargetInfo {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: String,
}

/// CSS layout viewport dimensions.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ViewportSize {
    #[serde(default = "default_vw")]
    pub w: u32,
    #[serde(default = "default_vh")]
    pub h: u32,
}

fn default_vw() -> u32 {
    1280
}
fn default_vh() -> u32 {
    800
}

impl Default for ViewportSize {
    fn default() -> Self {
        Self { w: 1280, h: 800 }
    }
}

/// Browser window outer/inner screen metrics for HUD alignment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CdpScreenMetrics {
    #[serde(default)]
    pub sx: f64,
    #[serde(default)]
    pub sy: f64,
    #[serde(default)]
    pub ow: f64,
    #[serde(default)]
    pub oh: f64,
    #[serde(default)]
    pub iw: f64,
    #[serde(default)]
    pub ih: f64,
    #[serde(default)]
    pub inset_top: f64,
}

/// Result of the single-shot combined DOM probe (`probe_page_state`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CdpProbeResult {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub dom_hash: String,
    #[serde(default)]
    pub focused_ref: String,
    #[serde(default)]
    pub viewport: ViewportSize,
    #[serde(default)]
    pub screen_metrics: Option<CdpScreenMetrics>,
    #[serde(default)]
    pub auth_gate: AuthGate,
    #[serde(default)]
    pub elements: Vec<UiElementInfo>,
}

struct ActiveConnection {
    ws_url: String,
    sink: Arc<AsyncMutex<WsSink>>,
    closed: Arc<AtomicBool>,
    reader_task: JoinHandle<()>,
}

impl ActiveConnection {
    fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.reader_task.is_finished()
    }

    async fn shutdown(self) {
        self.closed.store(true, Ordering::Release);
        {
            let mut sink = self.sink.lock().await;
            let _ = sink.send(Message::Close(None)).await;
            let _ = sink.close().await;
        }
        self.reader_task.abort();
    }
}

struct SessionStateCache {
    target_id: Option<String>,
    preferred_ws_url: Option<String>,
    viewport_size: (u32, u32),
    viewport_ts: f64,
    cached_screen_metrics: Option<CdpScreenMetrics>,
    last_probe: Option<CdpProbeResult>,
    last_probe_ts: f64,
    last_elements: Vec<UiElementInfo>,
    last_dom_hash: String,
    last_load_ts: f64,
}

impl SessionStateCache {
    fn new(target_id: Option<String>, ws_url: Option<String>) -> Self {
        Self {
            target_id,
            preferred_ws_url: ws_url,
            viewport_size: (1280, 800),
            viewport_ts: 0.0,
            cached_screen_metrics: None,
            last_probe: None,
            last_probe_ts: 0.0,
            last_elements: Vec::new(),
            last_dom_hash: String::new(),
            last_load_ts: 0.0,
        }
    }
}

/// Async pipelined multi-lane CDP session bound to one browser page target.
pub struct CdpSession {
    pub port: u16,
    conn_lock: AsyncMutex<Option<ActiveConnection>>,
    pending: PendingMap,
    next_msg_id: AtomicU64,
    cache: Arc<StdRwLock<SessionStateCache>>,
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.conn_lock.try_lock() {
            if let Some(conn) = guard.take() {
                conn.closed.store(true, Ordering::Release);
                conn.reader_task.abort();
            }
        }
    }
}

/// Allocate an ephemeral unused localhost TCP port for `--remote-debugging-port`.
pub fn allocate_free_port() -> Result<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0").context("bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

/// Locate an installed Chromium-family browser binary across macOS, Windows, and Linux.
pub fn find_browser_binary() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let candidates = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ];
        for path in candidates {
            if Path::new(path).is_file() {
                return Some(path.to_string());
            }
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        let mut candidates = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"] {
            if let Ok(base) = std::env::var(env_key) {
                candidates.push(format!(r"{base}\Google\Chrome\Application\chrome.exe"));
                candidates.push(format!(r"{base}\Microsoft\Edge\Application\msedge.exe"));
                candidates.push(format!(
                    r"{base}\BraveSoftware\Brave-Browser\Application\brave.exe"
                ));
            }
        }
        for path in candidates {
            if Path::new(&path).is_file() {
                return Some(path);
            }
        }
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "brave-browser",
        ];
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for name in names {
                    let full = dir.join(name);
                    if full.is_file() {
                        return full.to_str().map(|s| s.to_string());
                    }
                }
            }
        }
        None
    }
}

/// Find the main browser process PID listening on `--remote-debugging-port=<port>` (Unix helper).
pub fn find_cdp_browser_pid(port: u16) -> u32 {
    #[cfg(unix)]
    {
        if port == 0 {
            return 0;
        }
        let needle = format!("--remote-debugging-port={port}");
        let Ok(out) = std::process::Command::new("ps")
            .args(["-ax", "-o", "pid=,command="])
            .output()
        else {
            return 0;
        };
        if !out.status.success() {
            return 0;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if line.contains(&needle) && !line.contains("--type=") && !line.contains("grep") {
                if let Some(pid_str) = line.split_whitespace().next() {
                    if let Ok(pid) = pid_str.parse::<u32>() {
                        return pid;
                    }
                }
            }
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = port;
        0
    }
}

/// Percent-encode a URL for Chromium's `/json/new?<url>` endpoint, preserving safe URL chars.
fn percent_encode_target_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len() + 16);
    for &b in url.as_bytes() {
        let is_safe = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b':' | b'/' | b'?' | b'&' | b'=' | b'%' | b'#' | b'+' | b'-' | b'_' | b'.' | b'~'
            );
        if is_safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parse `ws://host:port/path` into `(host, port)`.
fn parse_ws_host_port(ws_url: &str) -> Result<(String, u16)> {
    let rest = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))
        .ok_or_else(|| anyhow!("Unsupported WebSocket URL scheme: {ws_url}"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.starts_with('[') {
        // IPv6 literal `[::1]:9222`
        if let Some((host_part, port_part)) = authority.rsplit_once("]:") {
            let host = host_part.trim_start_matches('[').to_string();
            let port = port_part.parse::<u16>().context("parse IPv6 ws port")?;
            return Ok((host, port));
        }
        let host = authority
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        return Ok((host, 80));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        let port = port_str.parse::<u16>().context("parse ws port")?;
        Ok((host.to_string(), port))
    } else {
        Ok((authority.to_string(), 80))
    }
}

/// Minimal async HTTP/1.1 client over `tokio::net::TcpStream` for localhost CDP control endpoints.
async fn http_request_local(
    port: u16,
    method: &str,
    path: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>)> {
    tokio::time::timeout(timeout, async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .with_context(|| format!("connect CDP HTTP 127.0.0.1:{port}"))?;
        let _ = stream.set_nodelay(true);

        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        // Read until header terminator `\r\n\r\n`.
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("CDP HTTP connection closed before headers"));
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 64 * 1024 {
                return Err(anyhow!("CDP HTTP headers exceeded 64 KiB"));
            }
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = header_str.split("\r\n");
        let status_line = lines
            .next()
            .ok_or_else(|| anyhow!("Empty CDP HTTP status line"))?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| anyhow!("Invalid CDP HTTP status line: {status_line}"))?;

        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vl = v.trim().to_ascii_lowercase();
                if kl == "content-length" {
                    content_length = vl.parse::<usize>().ok();
                } else if kl == "transfer-encoding" && vl.contains("chunked") {
                    is_chunked = true;
                }
            }
        }

        let mut body = buf.split_off(header_end + 4);
        if is_chunked {
            // Read remaining bytes to EOF (Connection: close) then decode HTTP chunked stream.
            stream.read_to_end(&mut body).await?;
            let decoded = decode_chunked_body(&body)?;
            Ok((status, decoded))
        } else if let Some(len) = content_length {
            while body.len() < len {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            body.truncate(len);
            Ok((status, body))
        } else {
            stream.read_to_end(&mut body).await?;
            Ok((status, body))
        }
    })
    .await
    .map_err(|_| anyhow!("CDP HTTP {method} {path} timed out"))?
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let Some(rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[i..i + rel])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_line, 16)
            .with_context(|| format!("invalid HTTP chunk size: {size_line:?}"))?;
        i += rel + 2;
        if chunk_len == 0 {
            break;
        }
        let end = (i + chunk_len).min(raw.len());
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw[i..].starts_with(b"\r\n") {
            i += 2;
        }
    }
    Ok(out)
}

fn map_cdp_key(main: &str) -> (String, String, u32) {
    match main {
        "enter" | "return" => ("Enter".into(), "Enter".into(), 13),
        "tab" => ("Tab".into(), "Tab".into(), 9),
        "backspace" => ("Backspace".into(), "Backspace".into(), 8),
        "esc" | "escape" => ("Escape".into(), "Escape".into(), 27),
        "space" => (" ".into(), "Space".into(), 32),
        "delete" => ("Delete".into(), "Delete".into(), 46),
        "up" => ("ArrowUp".into(), "ArrowUp".into(), 38),
        "down" => ("ArrowDown".into(), "ArrowDown".into(), 40),
        "left" => ("ArrowLeft".into(), "ArrowLeft".into(), 37),
        "right" => ("ArrowRight".into(), "ArrowRight".into(), 39),
        "home" => ("Home".into(), "Home".into(), 36),
        "end" => ("End".into(), "End".into(), 35),
        "pageup" => ("PageUp".into(), "PageUp".into(), 33),
        "pagedown" => ("PageDown".into(), "PageDown".into(), 34),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next().unwrap();
            let upper = ch.to_ascii_uppercase();
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                s.to_string()
            };
            (s.to_string(), code, upper as u32)
        }
        other => (other.to_string(), other.to_string(), 0),
    }
}

impl CdpSession {
    /// Construct a new CDP session targeting a localhost Chrome/Edge debugging port.
    pub fn new(port: u16, target_id: Option<String>, ws_url: Option<String>) -> Self {
        Self {
            port,
            conn_lock: AsyncMutex::new(None),
            pending: Arc::new(StdMutex::new(HashMap::new())),
            next_msg_id: AtomicU64::new(0),
            cache: Arc::new(StdRwLock::new(SessionStateCache::new(target_id, ws_url))),
        }
    }

    pub fn allocate_free_port() -> Result<u16> {
        allocate_free_port()
    }

    pub fn find_browser_binary() -> Option<String> {
        find_browser_binary()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn target_id(&self) -> Option<String> {
        self.cache.read().ok().and_then(|c| c.target_id.clone())
    }

    pub fn viewport_size(&self) -> (u32, u32) {
        self.cache
            .read()
            .map(|c| c.viewport_size)
            .unwrap_or((1280, 800))
    }

    pub fn last_dom_hash(&self) -> String {
        self.cache
            .read()
            .map(|c| c.last_dom_hash.clone())
            .unwrap_or_default()
    }

    pub fn last_load_ts(&self) -> f64 {
        self.cache.read().map(|c| c.last_load_ts).unwrap_or(0.0)
    }

    pub fn last_title(&self) -> String {
        self.cache
            .read()
            .ok()
            .and_then(|c| c.last_probe.as_ref().map(|p| p.title.clone()))
            .unwrap_or_default()
    }

    pub fn cached_screen_metrics(&self) -> Option<CdpScreenMetrics> {
        self.cache
            .read()
            .ok()
            .and_then(|c| c.cached_screen_metrics.clone())
    }

    /// List open page targets (excluding `devtools://` targets) on a running CDP port.
    pub async fn list_targets(port: u16, timeout: Duration) -> Result<Vec<CdpTargetInfo>> {
        let (status, body) = http_request_local(port, "GET", "/json/list", timeout).await?;
        if !(200..300).contains(&status) {
            return Err(anyhow!("CDP /json/list returned HTTP {status}"));
        }
        let all: Vec<CdpTargetInfo> =
            serde_json::from_slice(&body).context("parse CDP /json/list JSON")?;
        Ok(all
            .into_iter()
            .filter(|t| {
                t.target_type == "page"
                    && !t.web_socket_debugger_url.is_empty()
                    && !t.url.starts_with("devtools://")
            })
            .collect())
    }

    /// Create a new independent tab/lane in an already-running CDP browser (<60ms!).
    /// Tries `PUT /json/new?<url>` first (Chrome 111+), then falls back to `GET`.
    pub async fn create_target(
        port: u16,
        url: &str,
        timeout: Duration,
    ) -> Result<CdpTargetInfo> {
        let target_url = if url.trim().is_empty() {
            "about:blank"
        } else {
            url.trim()
        };
        let encoded = percent_encode_target_url(target_url);
        let path = format!("/json/new?{encoded}");

        let mut last_err = anyhow!("Failed to create CDP target");
        for method in ["PUT", "GET"] {
            match http_request_local(port, method, &path, timeout).await {
                Ok((status, body)) if (200..300).contains(&status) => {
                    if let Ok(info) = serde_json::from_slice::<CdpTargetInfo>(&body) {
                        if !info.web_socket_debugger_url.is_empty() {
                            return Ok(info);
                        }
                    }
                    last_err = anyhow!("CDP {method} /json/new returned incomplete target info");
                }
                Ok((status, _)) => {
                    last_err = anyhow!("CDP {method} /json/new returned HTTP {status}");
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    /// Activate (bring to front within browser tab strip) a CDP target by ID.
    pub async fn activate_target(port: u16, target_id: &str, timeout: Duration) -> Result<bool> {
        let path = format!("/json/activate/{target_id}");
        let (status, _) = http_request_local(port, "GET", &path, timeout).await?;
        Ok((200..300).contains(&status))
    }

    /// Close a CDP page target by ID.
    pub async fn close_target(port: u16, target_id: &str, timeout: Duration) -> Result<bool> {
        let path = format!("/json/close/{target_id}");
        let (status, _) = http_request_local(port, "GET", &path, timeout).await?;
        Ok((200..300).contains(&status))
    }

    async fn discover_page_ws_url(&self) -> Result<String> {
        let (preferred_ws, wanted_tid) = {
            let guard = self.cache.read().unwrap();
            (guard.preferred_ws_url.clone(), guard.target_id.clone())
        };

        if let (Some(pref_ws), Some(tid)) = (&preferred_ws, &wanted_tid) {
            match Self::list_targets(self.port, Duration::from_millis(1500)).await {
                Ok(pages) => {
                    if let Some(hit) = pages.iter().find(|p| p.id == *tid) {
                        return Ok(hit.web_socket_debugger_url.clone());
                    }
                }
                Err(_) => return Ok(pref_ws.clone()),
            }
        }

        let pages = Self::list_targets(self.port, Duration::from_millis(1500)).await?;
        if pages.is_empty() {
            return Err(anyhow!("No active CDP page target on port {}", self.port));
        }

        if let Some(tid) = wanted_tid {
            if let Some(hit) = pages.iter().find(|p| p.id == tid) {
                return Ok(hit.web_socket_debugger_url.clone());
            }
        }

        let first = &pages[0];
        if let Ok(mut guard) = self.cache.write() {
            guard.target_id = Some(first.id.clone());
        }
        Ok(first.web_socket_debugger_url.clone())
    }

    /// Poll until a page target is available and WebSocket connection + enable calls succeed.
    pub async fn wait_until_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(ws_url) = self.discover_page_ws_url().await {
                if self.ensure_connected(Some(&ws_url)).await.is_ok() {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        false
    }

    async fn ensure_connected(&self, force_url: Option<&str>) -> Result<Arc<AsyncMutex<WsSink>>> {
        let mut guard = self.conn_lock.lock().await;
        if let Some(conn) = guard.as_ref() {
            if conn.is_alive() && force_url.map(|u| u == conn.ws_url).unwrap_or(true) {
                return Ok(Arc::clone(&conn.sink));
            }
        }

        // Tear down any dead or superseded connection first.
        if let Some(old) = guard.take() {
            old.shutdown().await;
        }

        let target_url = match force_url {
            Some(u) => u.to_string(),
            None => {
                let pref = self
                    .cache
                    .read()
                    .ok()
                    .and_then(|c| c.preferred_ws_url.clone());
                match pref {
                    Some(u) => u,
                    None => self.discover_page_ws_url().await?,
                }
            }
        };

        let (host, port) = parse_ws_host_port(&target_url)?;
        let tcp = tokio::time::timeout(
            Duration::from_secs(5),
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| anyhow!("CDP WebSocket TCP connect timed out: {target_url}"))?
        .with_context(|| format!("CDP WebSocket TCP connect failed: {target_url}"))?;
        let _ = tcp.set_nodelay(true);

        let (ws_stream, _resp) =
            tokio::time::timeout(Duration::from_secs(5), client_async(&target_url, tcp))
                .await
                .map_err(|_| anyhow!("CDP WebSocket handshake timed out: {target_url}"))?
                .with_context(|| format!("CDP WebSocket handshake failed: {target_url}"))?;

        let (sink, mut stream) = ws_stream.split();
        let sink = Arc::new(AsyncMutex::new(sink));
        let closed = Arc::new(AtomicBool::new(false));

        let pending_bg = Arc::clone(&self.pending);
        let cache_bg = Arc::clone(&self.cache);
        let closed_bg = Arc::clone(&closed);
        let sink_bg = Arc::clone(&sink);

        let reader_task = tokio::spawn(async move {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(Message::Text(text)) => {
                        let Ok(msg) = serde_json::from_str::<Value>(text.as_ref()) else {
                            continue;
                        };
                        if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                            let tx = pending_bg.lock().ok().and_then(|mut map| map.remove(&id));
                            if let Some(tx) = tx {
                                if let Some(err) = msg.get("error") {
                                    let _ = tx.send(Err(anyhow!("CDP error: {err}")));
                                } else {
                                    let res = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                                    let _ = tx.send(Ok(res));
                                }
                            }
                        } else if let Some(ev_method) = msg.get("method").and_then(|v| v.as_str()) {
                            // Lightweight async CDP event handling (zero polling!)
                            match ev_method {
                                "Page.frameResized" => {
                                    if let Ok(mut c) = cache_bg.write() {
                                        c.viewport_ts = 0.0;
                                    }
                                }
                                "Page.loadEventFired"
                                | "Page.frameNavigated"
                                | "Page.domContentEventFired" => {
                                    if let Ok(mut c) = cache_bg.write() {
                                        c.last_load_ts = now_unix_secs();
                                        c.last_probe_ts = 0.0;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Message::Ping(payload)) => {
                        let mut s = sink_bg.lock().await;
                        let _ = s.send(Message::Pong(payload)).await;
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }

            closed_bg.store(true, Ordering::Release);
            if let Ok(mut map) = pending_bg.lock() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(anyhow!("CDP WebSocket connection closed")));
                }
            }
        });

        *guard = Some(ActiveConnection {
            ws_url: target_url,
            sink: Arc::clone(&sink),
            closed,
            reader_task,
        });
        drop(guard);

        // Pipeline Page.enable + Runtime.enable in ONE flush immediately on connect!
        let _ = self
            .send_pipelined_on_sink(
                &sink,
                &[("Page.enable", json!({})), ("Runtime.enable", json!({}))],
                Duration::from_secs(3),
            )
            .await?;

        Ok(sink)
    }

    async fn send_pipelined_on_sink(
        &self,
        sink: &Arc<AsyncMutex<WsSink>>,
        calls: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }

        let mut req_ids = Vec::with_capacity(calls.len());
        let mut receivers = Vec::with_capacity(calls.len());
        let mut frames = Vec::with_capacity(calls.len());

        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| anyhow!("CDP pending map poisoned"))?;
            for (method, params) in calls {
                let id = self.next_msg_id.fetch_add(1, Ordering::Relaxed) + 1;
                let (tx, rx) = oneshot::channel();
                map.insert(id, tx);
                req_ids.push(id);
                receivers.push((id, (*method).to_string(), rx));
                let payload = json!({
                    "id": id,
                    "method": *method,
                    "params": params,
                })
                .to_string();
                frames.push(payload);
            }
        }

        // Feed ALL frames into the WebSocket sink and flush ONCE (true TCP pipelining!).
        let send_res: Result<()> = async {
            let mut s = sink.lock().await;
            for frame in frames {
                s.feed(Message::text(frame))
                    .await
                    .context("feed CDP WebSocket frame")?;
            }
            s.flush().await.context("flush pipelined CDP burst")?;
            Ok(())
        }
        .await;

        if let Err(e) = send_res {
            if let Ok(mut map) = self.pending.lock() {
                for id in &req_ids {
                    map.remove(id);
                }
            }
            return Err(e);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut results = Vec::with_capacity(receivers.len());

        for (id, method, rx) in receivers {
            let waited = tokio::time::timeout_at(deadline, rx).await;
            match waited {
                Ok(Ok(Ok(val))) => results.push(val),
                Ok(Ok(Err(e))) => {
                    self.cleanup_pending(&req_ids);
                    return Err(anyhow!("CDP {method} error: {e}"));
                }
                Ok(Err(_)) => {
                    self.cleanup_pending(&req_ids);
                    return Err(anyhow!("CDP {method} aborted (channel closed)"));
                }
                Err(_) => {
                    if let Ok(mut map) = self.pending.lock() {
                        map.remove(&id);
                    }
                    self.cleanup_pending(&req_ids);
                    return Err(anyhow!("CDP {method} timed out"));
                }
            }
        }

        Ok(results)
    }

    fn cleanup_pending(&self, ids: &[u64]) {
        if let Ok(mut map) = self.pending.lock() {
            for id in ids {
                map.remove(id);
            }
        }
    }

    async fn reset_connection(&self) {
        let old = {
            let mut guard = self.conn_lock.lock().await;
            guard.take()
        };
        if let Some(conn) = old {
            conn.shutdown().await;
        }
        if let Ok(mut c) = self.cache.write() {
            c.preferred_ws_url = None;
        }
    }

    /// Send a single CDP RPC call with automatic reconnect retry on transport failure.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, DEFAULT_TIMEOUT)
            .await
    }

    /// Send a single CDP RPC call with a custom timeout.
    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let mut results = self
            .call_pipeline_with_timeout(&[(method, params)], timeout)
            .await?;
        Ok(results.pop().unwrap_or_else(|| json!({})))
    }

    /// Send N CDP commands in ONE pipelined WebSocket flush and await all responses.
    pub async fn call_pipeline(&self, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
        self.call_pipeline_with_timeout(calls, DEFAULT_TIMEOUT)
            .await
    }

    /// Send N CDP commands in ONE pipelined WebSocket flush with a custom timeout.
    pub async fn call_pipeline_with_timeout(
        &self,
        calls: &[(&str, Value)],
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        match self.ensure_connected(None).await {
            Ok(sink) => match self.send_pipelined_on_sink(&sink, calls, timeout).await {
                Ok(res) => return Ok(res),
                Err(_) => {
                    self.reset_connection().await;
                }
            },
            Err(_) => {
                self.reset_connection().await;
            }
        }
        let sink = self.ensure_connected(None).await?;
        self.send_pipelined_on_sink(&sink, calls, timeout).await
    }

    /// Navigate the attached page target to a URL.
    pub async fn navigate(&self, url: &str) -> Result<()> {
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        self.call("Page.navigate", json!({ "url": url })).await?;
        Ok(())
    }

    /// Bring this tab/target to front (activates target tab + `Page.bringToFront`).
    pub async fn bring_to_front(&self) -> Result<()> {
        if let Some(tid) = self.target_id() {
            let _ = Self::activate_target(self.port, &tid, Duration::from_millis(1500)).await;
        }
        self.call("Page.bringToFront", json!({})).await?;
        Ok(())
    }

    async fn get_viewport_cached(&self) -> (u32, u32) {
        let now = now_unix_secs();
        {
            if let Ok(c) = self.cache.read() {
                if (now - c.viewport_ts) < 3.0 && c.viewport_size.0 > 50 && c.viewport_size.1 > 50 {
                    return c.viewport_size;
                }
            }
        }
        if let Ok(metrics) = self.call("Page.getLayoutMetrics", json!({})).await {
            let vp = metrics
                .get("cssLayoutViewport")
                .or_else(|| metrics.get("layoutViewport"));
            if let Some(vp) = vp {
                let w = vp.get("clientWidth").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let h = vp.get("clientHeight").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if w > 50 && h > 50 {
                    if let Ok(mut c) = self.cache.write() {
                        c.viewport_size = (w, h);
                        c.viewport_ts = now;
                    }
                    return (w, h);
                }
            }
        }
        self.viewport_size()
    }

    /// Map normalized `0..=1000` coordinates to CSS viewport pixel coordinates.
    pub async fn norm_to_viewport(&self, norm_x: f64, norm_y: f64) -> (f64, f64) {
        let (vw, vh) = self.get_viewport_cached().await;
        let nx = norm_x.clamp(0.0, 1000.0);
        let ny = norm_y.clamp(0.0, 1000.0);
        let vx = (((nx / 1000.0) * (vw.saturating_sub(1).max(1) as f64)) * 10.0).round() / 10.0;
        let vy = (((ny / 1000.0) * (vh.saturating_sub(1).max(1) as f64)) * 10.0).round() / 10.0;
        (vx, vy)
    }

    /// Single-shot combined ~4ms JS DOM probe returning url, title, dom_hash, focused_ref,
    /// viewport, screen_metrics, auth_gate, and `@e1..@eN` interactive elements.
    pub async fn probe_page_state(&self, max_items: usize, force: bool) -> CdpProbeResult {
        let now = now_unix_secs();
        if !force {
            if let Ok(c) = self.cache.read() {
                if let Some(ref probe) = c.last_probe {
                    if (now - c.last_probe_ts) < 0.12 {
                        return probe.clone();
                    }
                }
            }
        }

        let expr = format!("({COMBINED_PROBE_JS})({max_items})");
        if let Ok(res) = self
            .call_with_timeout(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Duration::from_secs(3),
            )
            .await
        {
            if let Some(val) = res.get("result").and_then(|r| r.get("value")).cloned() {
                if let Ok(mut probe) = serde_json::from_value::<CdpProbeResult>(val) {
                    for el in &mut probe.elements {
                        el.ensure_ref();
                    }
                    if let Ok(mut c) = self.cache.write() {
                        if probe.viewport.w > 50 && probe.viewport.h > 50 {
                            c.viewport_size = (probe.viewport.w, probe.viewport.h);
                            c.viewport_ts = now;
                        }
                        if let Some(ref sm) = probe.screen_metrics {
                            if sm.ow > 50.0 {
                                c.cached_screen_metrics = Some(sm.clone());
                            }
                        }
                        c.last_elements = probe.elements.clone();
                        c.last_dom_hash = probe.dom_hash.clone();
                        c.last_probe = Some(probe.clone());
                        c.last_probe_ts = now;
                    }
                    return probe;
                }
            }
        }

        // Graceful cached fallback if JS evaluation fails transiently.
        let c = self.cache.read().unwrap();
        CdpProbeResult {
            url: String::new(),
            title: String::new(),
            dom_hash: c.last_dom_hash.clone(),
            focused_ref: String::new(),
            viewport: ViewportSize {
                w: c.viewport_size.0,
                h: c.viewport_size.1,
            },
            screen_metrics: c.cached_screen_metrics.clone(),
            auth_gate: AuthGate::default(),
            elements: c.last_elements.clone(),
        }
    }

    /// Zero-reencode raw JPEG base64 screenshot directly from Chromium compositor.
    pub async fn capture_screenshot_raw(&self, quality: u8) -> Result<(String, u32, u32)> {
        let q = quality.clamp(40, 92);
        let res = self
            .call_with_timeout(
                "Page.captureScreenshot",
                json!({
                    "format": "jpeg",
                    "quality": q,
                    "captureBeyondViewport": false
                }),
                Duration::from_secs(4),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("CDP Page.captureScreenshot returned empty data"))?
            .to_string();
        let (vw, vh) = self.viewport_size();
        Ok((b64, vw, vh))
    }

    /// Capture raw decoded JPEG bytes and image dimensions `(bytes, width, height)`.
    pub async fn capture_screenshot_bytes(&self, quality: u8) -> Result<(Vec<u8>, u32, u32)> {
        let (b64, vw, vh) = self.capture_screenshot_raw(quality).await?;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .context("decode CDP screenshot base64")?;
        let (w, h) = image::ImageReader::new(Cursor::new(&raw))
            .with_guessed_format()
            .ok()
            .and_then(|r| r.into_dimensions().ok())
            .unwrap_or((vw, vh));
        Ok((raw, w, h))
    }

    /// Pipelined mouse click (`mouseMoved + clicks*(mousePressed + mouseReleased)` in ONE burst!).
    pub async fn click(
        &self,
        norm_x: f64,
        norm_y: f64,
        button: &str,
        clicks: u32,
    ) -> Result<Value> {
        let (vx, vy) = self.norm_to_viewport(norm_x, norm_y).await;
        let btn = match button.trim().to_ascii_lowercase().as_str() {
            "right" => "right",
            "middle" => "middle",
            _ => "left",
        };
        let click_count = clicks.clamp(1, 3);
        let mut cmds: Vec<(&str, Value)> = Vec::with_capacity(1 + (click_count as usize) * 2);
        cmds.push((
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": vx, "y": vy }),
        ));
        for idx in 1..=click_count {
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": vx,
                    "y": vy,
                    "button": btn,
                    "clickCount": idx
                }),
            ));
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": vx,
                    "y": vy,
                    "button": btn,
                    "clickCount": idx
                }),
            ));
        }
        self.call_pipeline(&cmds).await?;
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_cdp_pipelined",
            "viewport_x": vx,
            "viewport_y": vy
        }))
    }

    /// Resolve `@e12`, `e12`, `12`, or visible text/label/placeholder against the DOM in <5ms.
    pub async fn resolve_semantic_element(&self, target: &str) -> Option<UiElementInfo> {
        let q = target.trim();
        if q.is_empty() {
            return None;
        }

        let cached_elems = self
            .cache
            .read()
            .map(|c| c.last_elements.clone())
            .unwrap_or_default();
        let elems = if cached_elems.is_empty() {
            self.probe_page_state(60, false).await.elements
        } else {
            cached_elems
        };

        let clean_ref = q.trim_start_matches('@').to_ascii_lowercase();
        for el in &elems {
            if el.ref_id.to_ascii_lowercase() == clean_ref || el.index.to_string() == clean_ref {
                return Some(el.clone());
            }
        }

        // Refresh once for text queries so newly rendered elements are found.
        let fresh = self.probe_page_state(65, true).await.elements;
        let ql = q.to_lowercase();
        let mut best: Option<UiElementInfo> = None;
        let mut best_score: i32 = -1;

        for el in fresh {
            let name = el.name.to_lowercase();
            let val = el.value.to_lowercase();
            let mut score = if name == ql {
                100
            } else if name.starts_with(&ql) {
                80
            } else if name.contains(&ql) {
                60
            } else if !val.is_empty() && val.contains(&ql) {
                40
            } else {
                continue;
            };

            if matches!(
                el.role.as_str(),
                "button" | "input" | "searchbox" | "link" | "tab"
            ) {
                score += 12;
            }
            if score > best_score {
                best_score = score;
                best = Some(el);
            }
        }
        best
    }

    /// Semantic click by `@eN` ref or visible label.
    pub async fn click_semantic(
        &self,
        target: &str,
        button: &str,
        clicks: u32,
    ) -> SemanticActResult {
        let t0 = Instant::now();
        let Some(el) = self.resolve_semantic_element(target).await else {
            return SemanticActResult {
                ok: false,
                mode: "silent_cdp_semantic".into(),
                action: "click".into(),
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: Some(format!("DOM element not found: {target}")),
                ..Default::default()
            };
        };

        match self.click(el.x as f64, el.y as f64, button, clicks).await {
            Ok(detail) => SemanticActResult {
                ok: true,
                mode: "silent_cdp_pipelined".into(),
                action: "click".into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                stealth_used: false,
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: None,
                detail: Some(detail),
            },
            Err(e) => SemanticActResult {
                ok: false,
                mode: "silent_cdp_pipelined".into(),
                action: "click".into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: Some(e.to_string()),
                ..Default::default()
            },
        }
    }

    /// Semantic fill/type into an element resolved by `@eN` ref or visible label/placeholder.
    pub async fn type_semantic(
        &self,
        target: &str,
        text: &str,
        clear_first: bool,
        press_enter: bool,
    ) -> SemanticActResult {
        let t0 = Instant::now();
        let Some(el) = self.resolve_semantic_element(target).await else {
            return SemanticActResult {
                ok: false,
                mode: "silent_cdp_semantic".into(),
                action: "type".into(),
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: Some(format!("DOM element not found: {target}")),
                ..Default::default()
            };
        };

        match self
            .type_text(
                text,
                Some(el.x as f64),
                Some(el.y as f64),
                clear_first,
                press_enter,
            )
            .await
        {
            Ok(detail) => SemanticActResult {
                ok: true,
                mode: "silent_cdp_insert_text".into(),
                action: "type".into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                stealth_used: false,
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: None,
                detail: Some(detail),
            },
            Err(e) => SemanticActResult {
                ok: false,
                mode: "silent_cdp_insert_text".into(),
                action: "type".into(),
                matched_ref: Some(el.ref_id),
                matched_name: Some(el.name),
                matched_role: Some(el.role),
                x: Some(el.x),
                y: Some(el.y),
                elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                error: Some(e.to_string()),
                ..Default::default()
            },
        }
    }

    /// Move virtual mouse cursor inside the CDP viewport.
    pub async fn move_cursor(&self, norm_x: f64, norm_y: f64) -> Result<Value> {
        let (vx, vy) = self.norm_to_viewport(norm_x, norm_y).await;
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": vx, "y": vy }),
        )
        .await?;
        Ok(json!({
            "ok": true,
            "mode": "silent_cdp",
            "viewport_x": vx,
            "viewport_y": vy
        }))
    }

    /// Dispatch a CDP `mouseWheel` scroll event.
    pub async fn scroll(
        &self,
        direction: &str,
        ticks: i32,
        norm_x: f64,
        norm_y: f64,
    ) -> Result<Value> {
        let (vx, vy) = self.norm_to_viewport(norm_x, norm_y).await;
        let px = ticks.clamp(1, 30) * 110;
        let (dx, dy) = match direction.trim().to_ascii_lowercase().as_str() {
            "down" => (0, px),
            "up" => (0, -px),
            "right" => (px, 0),
            "left" => (-px, 0),
            _ => (0, 0),
        };
        self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": vx,
                "y": vy,
                "deltaX": dx,
                "deltaY": dy
            }),
        )
        .await?;
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_cdp",
            "delta_x": dx,
            "delta_y": dy
        }))
    }

    /// Pipelined drag (`mouseMoved + mousePressed + 5 interpolated moves + mouseReleased`).
    pub async fn drag(
        &self,
        sx_norm: f64,
        sy_norm: f64,
        ex_norm: f64,
        ey_norm: f64,
    ) -> Result<Value> {
        let (vx1, vy1) = self.norm_to_viewport(sx_norm, sy_norm).await;
        let (vx2, vy2) = self.norm_to_viewport(ex_norm, ey_norm).await;
        let mut cmds: Vec<(&str, Value)> = Vec::with_capacity(8);
        cmds.push((
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": vx1, "y": vy1 }),
        ));
        cmds.push((
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": vx1,
                "y": vy1,
                "button": "left",
                "clickCount": 1
            }),
        ));
        for i in 1..=5 {
            let frac = (i as f64) / 5.0;
            let ix = ((vx1 + (vx2 - vx1) * frac) * 10.0).round() / 10.0;
            let iy = ((vy1 + (vy2 - vy1) * frac) * 10.0).round() / 10.0;
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": ix, "y": iy, "buttons": 1 }),
            ));
        }
        cmds.push((
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": vx2,
                "y": vy2,
                "button": "left",
                "clickCount": 1
            }),
        ));
        self.call_pipeline(&cmds).await?;
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        Ok(json!({ "ok": true, "mode": "silent_cdp_pipelined" }))
    }

    /// Dispatch a key or shortcut chord (e.g. `enter`, `cmd+a`, `ctrl+shift+k`).
    pub async fn press_key(&self, keys: &str) -> Result<Value> {
        let normalized = keys.replace('-', "+");
        let parts: Vec<String> = normalized
            .split('+')
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.is_empty() {
            return Ok(json!({ "ok": false, "error": "Empty key" }));
        }

        let mut modifiers: u32 = 0;
        for m in &parts[..parts.len() - 1] {
            match m.as_str() {
                "alt" | "opt" | "option" => modifiers |= 1,
                "ctrl" | "control" => modifiers |= 2,
                "cmd" | "command" | "meta" | "win" | "super" => modifiers |= 4,
                "shift" => modifiers |= 8,
                _ => {}
            }
        }
        let main = parts.last().unwrap().as_str();

        if (modifiers == 2 || modifiers == 4) && main == "a" {
            self.call(
                "Runtime.evaluate",
                json!({
                    "expression": "(() => { const el = document.activeElement; if (el && typeof el.select === 'function') el.select(); else document.execCommand('selectAll'); })()"
                }),
            )
            .await?;
            return Ok(json!({ "ok": true, "mode": "silent_cdp", "keys": keys }));
        }

        let (k_str, code_str, vk) = map_cdp_key(main);
        self.call_pipeline(&[
            (
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "modifiers": modifiers,
                    "key": k_str,
                    "code": code_str,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk
                }),
            ),
            (
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": modifiers,
                    "key": k_str,
                    "code": code_str,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk
                }),
            ),
        ])
        .await?;
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_cdp_pipelined",
            "keys": keys
        }))
    }

    /// Pipelined text entry (optional focus click + optional clear + `Input.insertText` + optional Enter).
    pub async fn type_text(
        &self,
        text: &str,
        norm_x: Option<f64>,
        norm_y: Option<f64>,
        clear_first: bool,
        press_enter: bool,
    ) -> Result<Value> {
        let mut cmds: Vec<(&str, Value)> = Vec::new();
        if let (Some(nx), Some(ny)) = (norm_x, norm_y) {
            let (vx, vy) = self.norm_to_viewport(nx, ny).await;
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": vx, "y": vy }),
            ));
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": vx,
                    "y": vy,
                    "button": "left",
                    "clickCount": 1
                }),
            ));
            cmds.push((
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": vx,
                    "y": vy,
                    "button": "left",
                    "clickCount": 1
                }),
            ));
        }

        if clear_first {
            cmds.push((
                "Runtime.evaluate",
                json!({
                    "expression": "(() => { const el = document.activeElement; if (!el) return; if ('value' in el) { el.value = ''; el.dispatchEvent(new Event('input', {bubbles:true})); } else if (el.isContentEditable) { el.textContent = ''; el.dispatchEvent(new Event('input', {bubbles:true})); } })()"
                }),
            ));
        }

        if !text.is_empty() {
            cmds.push(("Input.insertText", json!({ "text": text })));
        }

        if press_enter {
            cmds.push((
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyDown",
                    "modifiers": 0,
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13
                }),
            ));
            cmds.push((
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": 0,
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13
                }),
            ));
        }

        if !cmds.is_empty() {
            self.call_pipeline(&cmds).await?;
        }
        if let Ok(mut c) = self.cache.write() {
            c.last_probe_ts = 0.0;
        }
        Ok(json!({
            "ok": true,
            "mode": "silent_cdp_insert_text",
            "typed_length": text.chars().count()
        }))
    }

    /// Early-exit smart settle: returns as soon as a page load event fires OR DOM hash changes.
    pub async fn wait_for_dom_change(&self, baseline_hash: &str, timeout_ms: f64) -> ChangeResult {
        let t0 = Instant::now();
        let clamped_ms = timeout_ms.clamp(20.0, 5000.0);
        let deadline = t0 + Duration::from_secs_f64(clamped_ms / 1000.0);
        let start_load_ts = self.last_load_ts();

        while Instant::now() < deadline {
            if self.last_load_ts() > start_load_ts {
                return ChangeResult {
                    changed: true,
                    dom_hash: self.last_dom_hash(),
                    elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                    source: "cdp_load_event".into(),
                    ..Default::default()
                };
            }
            let probe = self.probe_page_state(40, true).await;
            if !baseline_hash.is_empty()
                && !probe.dom_hash.is_empty()
                && probe.dom_hash != baseline_hash
            {
                return ChangeResult {
                    changed: true,
                    dom_hash: probe.dom_hash,
                    elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
                    source: "cdp_dom_hash".into(),
                    ..Default::default()
                };
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        ChangeResult {
            changed: false,
            dom_hash: self.last_dom_hash(),
            elapsed_ms: round1(t0.elapsed().as_secs_f64() * 1000.0),
            source: "cdp_timeout".into(),
            ..Default::default()
        }
    }

    /// Poll DOM every 30ms until `query` text (case-insensitive) appears anywhere in `document.body`.
    pub async fn wait_for_text(&self, query: &str, timeout_ms: f64) -> Value {
        let t0 = Instant::now();
        let clamped_ms = timeout_ms.clamp(50.0, 15_000.0);
        let deadline = t0 + Duration::from_secs_f64(clamped_ms / 1000.0);
        let q_json = serde_json::to_string(&query.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
        let expr =
            format!("(document.body && (document.body.innerText || '').toLowerCase().includes({q_json}))");

        while Instant::now() < deadline {
            if let Ok(res) = self
                .call_with_timeout(
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                    Duration::from_millis(1500),
                )
                .await
            {
                if res
                    .get("result")
                    .and_then(|r| r.get("value"))
                    .and_then(|v| v.as_bool())
                    == Some(true)
                {
                    return json!({
                        "ok": true,
                        "found": true,
                        "elapsed_ms": round1(t0.elapsed().as_secs_f64() * 1000.0)
                    });
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        json!({
            "ok": true,
            "found": false,
            "elapsed_ms": round1(t0.elapsed().as_secs_f64() * 1000.0)
        })
    }

    pub async fn get_interactive_elements(&self, max_items: usize) -> Vec<UiElementInfo> {
        self.probe_page_state(max_items, false).await.elements
    }

    pub async fn get_window_screen_metrics(&self) -> Option<CdpScreenMetrics> {
        if let Some(sm) = self.cached_screen_metrics() {
            return Some(sm);
        }
        self.probe_page_state(20, false).await.screen_metrics
    }

    pub async fn detect_auth_gate(&self) -> AuthGate {
        self.probe_page_state(35, false).await.auth_gate
    }

    /// Cleanly close the active WebSocket connection and stop its background reader task.
    pub async fn close(&self) {
        let old = {
            let mut guard = self.conn_lock.lock().await;
            guard.take()
        };
        if let Some(conn) = old {
            conn.shutdown().await;
        }
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    struct MockState {
        targets: StdMutex<Vec<CdpTargetInfo>>,
        recorded_methods: StdMutex<Vec<(String, Value)>>,
        next_target_seq: AtomicUsize,
        reject_put_new: AtomicBool,
        dom_hash: StdMutex<String>,
        body_text: StdMutex<String>,
        viewport: StdMutex<(u32, u32)>,
        layout_metrics_calls: AtomicUsize,
        send_events_on_cmd: StdMutex<Option<(String, String)>>,
    }

    impl MockState {
        fn new(port: u16) -> Self {
            let initial = CdpTargetInfo {
                id: "target-main-001".into(),
                target_type: "page".into(),
                title: "Initial Page".into(),
                url: "https://example.com".into(),
                web_socket_debugger_url: format!("ws://127.0.0.1:{port}/devtools/page/target-main-001"),
            };
            let devtools = CdpTargetInfo {
                id: "devtools-ignored".into(),
                target_type: "page".into(),
                title: "DevTools".into(),
                url: "devtools://devtools/bundled/inspector.html".into(),
                web_socket_debugger_url: format!("ws://127.0.0.1:{port}/devtools/page/devtools-ignored"),
            };
            Self {
                targets: StdMutex::new(vec![initial, devtools]),
                recorded_methods: StdMutex::new(Vec::new()),
                next_target_seq: AtomicUsize::new(2),
                reject_put_new: AtomicBool::new(false),
                dom_hash: StdMutex::new("a1b2c3d4".into()),
                body_text: StdMutex::new("Welcome to AGY Rust v5.0".into()),
                viewport: StdMutex::new((1280, 800)),
                layout_metrics_calls: AtomicUsize::new(0),
                send_events_on_cmd: StdMutex::new(None),
            }
        }
    }

    async fn spawn_mock_cdp_server() -> (u16, Arc<MockState>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(MockState::new(port));
        let state_bg = Arc::clone(&state);

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let st = Arc::clone(&state_bg);
                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 2048];
                    let Ok(n) = stream.peek(&mut peek_buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek_buf[..n]).to_ascii_lowercase();
                    if head.contains("upgrade: websocket") {
                        let Ok(ws) = accept_async(stream).await else {
                            return;
                        };
                        let (mut ws_tx, mut ws_rx) = ws.split();
                        while let Some(Ok(msg)) = ws_rx.next().await {
                            if let Message::Text(txt) = msg {
                                let Ok(val) = serde_json::from_str::<Value>(txt.as_ref()) else {
                                    continue;
                                };
                                let id = val.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                                let method = val
                                    .get("method")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let params = val.get("params").cloned().unwrap_or_else(|| json!({}));
                                st.recorded_methods
                                    .lock()
                                    .unwrap()
                                    .push((method.clone(), params.clone()));

                                let result = match method.as_str() {
                                    "Page.getLayoutMetrics" => {
                                        st.layout_metrics_calls.fetch_add(1, Ordering::Relaxed);
                                        let (vw, vh) = *st.viewport.lock().unwrap();
                                        json!({
                                            "cssLayoutViewport": {
                                                "clientWidth": vw,
                                                "clientHeight": vh
                                            }
                                        })
                                    }
                                    "Page.captureScreenshot" => {
                                        // Encode a tiny real 2x2 JPEG in-memory for byte verification.
                                        let img = image::RgbImage::new(2, 2);
                                        let mut jpeg_bytes = Vec::new();
                                        let mut cursor = Cursor::new(&mut jpeg_bytes);
                                        img.write_to(&mut cursor, image::ImageFormat::Jpeg)
                                            .unwrap();
                                        let b64 = base64::engine::general_purpose::STANDARD
                                            .encode(&jpeg_bytes);
                                        json!({ "data": b64 })
                                    }
                                    "Runtime.evaluate" => {
                                        let expr = params
                                            .get("expression")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("");
                                        if expr.contains("innerText") && expr.contains(".includes(") {
                                            let body = st.body_text.lock().unwrap().to_lowercase();
                                            let found = expr
                                                .split(".includes(\"")
                                                .nth(1)
                                                .and_then(|s| s.split("\")").next())
                                                .map(|needle| body.contains(needle))
                                                .unwrap_or(false);
                                            json!({ "result": { "value": found } })
                                        } else if expr.contains("authGate") {
                                            let (vw, vh) = *st.viewport.lock().unwrap();
                                            let dh = st.dom_hash.lock().unwrap().clone();
                                            json!({
                                                "result": {
                                                    "value": {
                                                        "url": "https://example.com/search",
                                                        "title": "Example Search",
                                                        "dom_hash": dh,
                                                        "focused_ref": "e1",
                                                        "viewport": { "w": vw, "h": vh },
                                                        "screen_metrics": {
                                                            "sx": 100.0, "sy": 80.0,
                                                            "ow": vw as f64, "oh": (vh + 72) as f64,
                                                            "iw": vw as f64, "ih": vh as f64,
                                                            "inset_top": 72.0
                                                        },
                                                        "auth_gate": {
                                                            "needed": false, "kind": "",
                                                            "title": "", "reason": "", "url": "https://example.com/search"
                                                        },
                                                        "elements": [
                                                            {
                                                                "index": 1, "ref": "e1", "role": "searchbox",
                                                                "name": "搜索", "value": "",
                                                                "x": 500, "y": 150, "width": 320, "height": 40,
                                                                "focused": true, "source": "cdp_dom"
                                                            },
                                                            {
                                                                "index": 2, "ref": "e2", "role": "button",
                                                                "name": "提交查询", "value": "",
                                                                "x": 700, "y": 150, "width": 88, "height": 40,
                                                                "focused": false, "source": "cdp_dom"
                                                            }
                                                        ]
                                                    }
                                                }
                                            })
                                        } else {
                                            json!({ "result": { "value": true } })
                                        }
                                    }
                                    _ => json!({}),
                                };

                                // Optionally emit an async CDP event before sending response.
                                let pending_ev = {
                                    let mut guard = st.send_events_on_cmd.lock().unwrap();
                                    if guard
                                        .as_ref()
                                        .map(|(trigger, _)| trigger == &method)
                                        .unwrap_or(false)
                                    {
                                        guard.take().map(|(_, ev)| ev)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(ev_method) = pending_ev {
                                    let ev = json!({ "method": ev_method, "params": {} }).to_string();
                                    let _ = ws_tx.send(Message::text(ev)).await;
                                }

                                let resp = json!({ "id": id, "result": result }).to_string();
                                if ws_tx.send(Message::text(resp)).await.is_err() {
                                    break;
                                }
                            } else if let Message::Close(_) = msg {
                                break;
                            }
                        }
                    } else {
                        // Minimal HTTP/1.1 mock handler for `/json/*`.
                        let mut req_buf = [0u8; 4096];
                        let Ok(rn) = stream.read(&mut req_buf).await else {
                            return;
                        };
                        let req_text = String::from_utf8_lossy(&req_buf[..rn]);
                        let first = req_text.lines().next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");

                        let (status_line, body, chunked) = if path == "/json/list" {
                            let list = st.targets.lock().unwrap().clone();
                            (
                                "HTTP/1.1 200 OK",
                                serde_json::to_string(&list).unwrap(),
                                false,
                            )
                        } else if let Some(url_q) = path.strip_prefix("/json/new?") {
                            if method == "PUT" && st.reject_put_new.load(Ordering::Relaxed) {
                                ("HTTP/1.1 405 Method Not Allowed", "Method Not Allowed".into(), false)
                            } else {
                                let seq = st.next_target_seq.fetch_add(1, Ordering::Relaxed);
                                let tid = format!("target-lane-{seq:03}");
                                let t = CdpTargetInfo {
                                    id: tid.clone(),
                                    target_type: "page".into(),
                                    title: format!("Lane {seq}"),
                                    url: url_q.to_string(),
                                    web_socket_debugger_url: format!(
                                        "ws://127.0.0.1:{port}/devtools/page/{tid}"
                                    ),
                                };
                                st.targets.lock().unwrap().push(t.clone());
                                (
                                    "HTTP/1.1 200 OK",
                                    serde_json::to_string(&t).unwrap(),
                                    // Exercise chunked transfer-encoding path on GET fallback!
                                    method == "GET",
                                )
                            }
                        } else if let Some(tid) = path.strip_prefix("/json/activate/") {
                            let exists = st.targets.lock().unwrap().iter().any(|t| t.id == tid);
                            if exists {
                                ("HTTP/1.1 200 OK", "Target activated".into(), false)
                            } else {
                                ("HTTP/1.1 404 Not Found", "No such target".into(), false)
                            }
                        } else if let Some(tid) = path.strip_prefix("/json/close/") {
                            let mut targets = st.targets.lock().unwrap();
                            let before = targets.len();
                            targets.retain(|t| t.id != tid);
                            if targets.len() < before {
                                ("HTTP/1.1 200 OK", "Target is closing".into(), false)
                            } else {
                                ("HTTP/1.1 404 Not Found", "No such target".into(), false)
                            }
                        } else {
                            ("HTTP/1.1 404 Not Found", "Not Found".into(), false)
                        };

                        let resp = if chunked {
                            format!(
                                "{status_line}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:X}\r\n{body}\r\n0\r\n\r\n",
                                body.len()
                            )
                        } else {
                            format!(
                                "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        };
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        });

        (port, state, handle)
    }

    #[tokio::test]
    async fn http_target_lifecycle_and_put_to_get_chunked_fallback() {
        let (port, state, server) = spawn_mock_cdp_server().await;

        let targets = CdpSession::list_targets(port, Duration::from_secs(2))
            .await
            .expect("list_targets");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "target-main-001");

        // Standard PUT /json/new
        let lane2 = CdpSession::create_target(port, "https://bilibili.com/v?q=rust", Duration::from_secs(2))
            .await
            .expect("create_target PUT");
        assert!(lane2.id.starts_with("target-lane-"));
        assert!(lane2.web_socket_debugger_url.contains(&lane2.id));

        // Force 405 on PUT -> verifies automatic fallback to GET + chunked body decoding!
        state.reject_put_new.store(true, Ordering::Relaxed);
        let lane3 = CdpSession::create_target(port, "https://github.com/rust-lang", Duration::from_secs(2))
            .await
            .expect("create_target GET chunked fallback");
        assert!(lane3.id.starts_with("target-lane-"));

        assert!(CdpSession::activate_target(port, &lane2.id, Duration::from_secs(2))
            .await
            .unwrap());
        assert!(CdpSession::close_target(port, &lane3.id, Duration::from_secs(2))
            .await
            .unwrap());

        let remaining = CdpSession::list_targets(port, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(remaining.len(), 2);

        server.abort();
    }

    #[tokio::test]
    async fn pipelined_actions_probe_semantic_fast_lane_and_screenshots() {
        let (port, state, server) = spawn_mock_cdp_server().await;
        let sess = CdpSession::new(port, None, None);
        assert!(sess.wait_until_ready(Duration::from_secs(2)).await);

        // Single-shot probe populates viewport, screen_metrics, auth_gate, elements, dom_hash.
        let probe = sess.probe_page_state(55, true).await;
        assert_eq!(probe.title, "Example Search");
        assert_eq!(probe.dom_hash, "a1b2c3d4");
        assert_eq!(probe.focused_ref, "e1");
        assert_eq!(probe.elements.len(), 2);
        assert_eq!(probe.elements[0].ref_id, "e1");
        assert_eq!(probe.screen_metrics.as_ref().unwrap().inset_top, 72.0);
        assert!(!probe.auth_gate.needed);

        // Pipelined click (mouseMoved + mousePressed + mouseReleased) with cached viewport (0 layout calls!).
        let click_res = sess.click(500.0, 250.0, "left", 1).await.unwrap();
        assert_eq!(click_res["ok"], true);
        assert_eq!(state.layout_metrics_calls.load(Ordering::Relaxed), 0);

        // Semantic click by @ref and semantic type by visible label.
        let sem_click = sess.click_semantic("@e2", "left", 1).await;
        assert!(sem_click.ok);
        assert_eq!(sem_click.matched_ref.as_deref(), Some("e2"));
        assert_eq!(sem_click.x, Some(700));

        let sem_type = sess.type_semantic("搜索", "Rust CDP", true, true).await;
        assert!(sem_type.ok);
        assert_eq!(sem_type.matched_name.as_deref(), Some("搜索"));

        // Move, scroll, drag, press_key (including cmd+a and regular chord), navigate, bring_to_front.
        sess.move_cursor(100.0, 200.0).await.unwrap();
        sess.scroll("down", 5, 500.0, 500.0).await.unwrap();
        sess.drag(100.0, 100.0, 900.0, 900.0).await.unwrap();
        sess.press_key("cmd+a").await.unwrap();
        sess.press_key("ctrl+shift+k").await.unwrap();
        sess.navigate("https://example.org").await.unwrap();
        sess.bring_to_front().await.unwrap();

        // Zero-reencode raw base64 JPEG & decoded JPEG bytes with real dimensions.
        let (b64, vw, vh) = sess.capture_screenshot_raw(76).await.unwrap();
        assert!(!b64.is_empty());
        assert_eq!((vw, vh), (1280, 800));
        let (bytes, iw, ih) = sess.capture_screenshot_bytes(80).await.unwrap();
        assert!(bytes.starts_with(&[0xFF, 0xD8])); // Valid JPEG SOI marker
        assert_eq!((iw, ih), (2, 2));

        // Verify key methods were actually sent to mock CDP server.
        let methods: Vec<String> = state
            .recorded_methods
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect();
        assert!(methods.contains(&"Page.enable".to_string()));
        assert!(methods.contains(&"Runtime.enable".to_string()));
        assert!(methods.contains(&"Input.insertText".to_string()));
        assert!(methods.contains(&"Input.dispatchMouseEvent".to_string()));
        assert!(methods.contains(&"Input.dispatchKeyEvent".to_string()));
        assert!(methods.contains(&"Page.bringToFront".to_string()));

        sess.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn async_cdp_events_invalidate_viewport_and_trigger_wait_for_dom_change() {
        let (port, state, server) = spawn_mock_cdp_server().await;
        let sess = CdpSession::new(port, None, None);
        assert!(sess.wait_until_ready(Duration::from_secs(2)).await);

        // Prime viewport cache via probe.
        let _ = sess.probe_page_state(20, true).await;
        assert_eq!(state.layout_metrics_calls.load(Ordering::Relaxed), 0);

        // Trigger async `Page.frameResized` event on next command, and change server viewport to 1440x900.
        *state.viewport.lock().unwrap() = (1440, 900);
        *state.send_events_on_cmd.lock().unwrap() =
            Some(("Input.dispatchMouseEvent".into(), "Page.frameResized".into()));
        sess.move_cursor(500.0, 500.0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Next click must re-fetch layout metrics because Page.frameResized invalidated cache!
        sess.click(500.0, 500.0, "left", 1).await.unwrap();
        assert_eq!(state.layout_metrics_calls.load(Ordering::Relaxed), 1);
        assert_eq!(sess.viewport_size(), (1440, 900));

        // Verify `wait_for_dom_change` exits early when `dom_hash` mutates.
        let state_mut = Arc::clone(&state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            *state_mut.dom_hash.lock().unwrap() = "deadbeef".into();
        });
        let chg = sess.wait_for_dom_change("a1b2c3d4", 1000.0).await;
        assert!(chg.changed);
        assert_eq!(chg.dom_hash, "deadbeef");
        assert!(chg.elapsed_ms < 500.0);

        // Verify `wait_for_text` matches case-insensitively.
        let found = sess.wait_for_text("agy rust v5.0", 500.0).await;
        assert_eq!(found["found"], true);
        let missing = sess.wait_for_text("nonexistent_token_xyz", 90.0).await;
        assert_eq!(missing["found"], false);

        sess.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn multi_lane_concurrent_sessions_run_in_parallel() {
        let (port, _state, server) = spawn_mock_cdp_server().await;
        let mut join_set = tokio::task::JoinSet::new();

        for i in 0..5 {
            join_set.spawn(async move {
                let target = CdpSession::create_target(
                    port,
                    &format!("https://example.com/lane-{i}"),
                    Duration::from_secs(2),
                )
                .await
                .expect("create lane");
                let sess = CdpSession::new(
                    port,
                    Some(target.id.clone()),
                    Some(target.web_socket_debugger_url.clone()),
                );
                assert!(sess.wait_until_ready(Duration::from_secs(2)).await);
                let probe = sess.probe_page_state(30, true).await;
                assert_eq!(probe.elements.len(), 2);
                let click = sess.click(250.0, 250.0, "left", 1).await.unwrap();
                assert_eq!(click["ok"], true);
                sess.close().await;
                target.id
            });
        }

        let mut lane_ids = Vec::new();
        while let Some(res) = join_set.join_next().await {
            lane_ids.push(res.expect("lane task panicked"));
        }
        assert_eq!(lane_ids.len(), 5);
        lane_ids.sort();
        lane_ids.dedup();
        assert_eq!(lane_ids.len(), 5);

        server.abort();
    }

    #[test]
    fn allocate_free_port_returns_nonzero() {
        let p = allocate_free_port().expect("free port");
        assert!(p > 0);
    }
}
