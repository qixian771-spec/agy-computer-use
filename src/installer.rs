use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use crate::platform::PlatformBackend;
use crate::types::{CaptureOptions, CaptureResult};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Embedded fallback copy of SKILL.md so a standalone moved binary can still self-install.
const EMBEDDED_SKILL_MD: &str = include_str!("../skills/computer-use/SKILL.md");

pub fn default_install_bin_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    if cfg!(target_os = "macos") {
        return Ok(home
            .join(".gemini")
            .join("agy-computer-use")
            .join("AGYComputerUse.app")
            .join("Contents")
            .join("MacOS")
            .join("agy-computer-use"));
    }
    let bin_name = if cfg!(target_os = "windows") {
        "agy-computer-use.exe"
    } else {
        "agy-computer-use"
    };
    Ok(home
        .join(".gemini")
        .join("agy-computer-use")
        .join("bin")
        .join(bin_name))
}

#[cfg(target_os = "macos")]
fn write_macos_bundle_metadata_and_sign(dst_bin: &Path) {
    // Only apply .app bundle Info.plist + codesign when installing into an *.app/Contents/MacOS/ path.
    let Some(macos_dir) = dst_bin.parent() else {
        return;
    };
    let Some(contents_dir) = macos_dir.parent() else {
        return;
    };
    let Some(app_dir) = contents_dir.parent() else {
        return;
    };
    let is_app_bundle = app_dir
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("app"))
        .unwrap_or(false);
    if !is_app_bundle {
        return;
    }

    let plist_path = contents_dir.join("Info.plist");
    let plist_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>agy-computer-use</string>
    <key>CFBundleIdentifier</key>
    <string>com.agy.computer-use</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>AGY Computer Use</string>
    <key>CFBundleDisplayName</key>
    <string>AGY Computer Use</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{VERSION}</string>
    <key>CFBundleVersion</key>
    <string>{VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>AGY Computer Use requires Screen Recording to capture windows at millisecond speed.</string>
    <key>NSAccessibilityUsageDescription</key>
    <string>AGY Computer Use requires Accessibility to inspect and control UI elements cleanly.</string>
</dict>
</plist>
"#
    );
    let _ = fs::write(&plist_path, plist_xml);

    // Strip quarantine attribute and sign the .app bundle with a stable CFBundleIdentifier so
    // macOS TCC persists Screen Recording & Accessibility permissions across launches.
    let _ = std::process::Command::new("xattr")
        .args(["-cr"])
        .arg(app_dir)
        .status();

    let sign_identity = detect_macos_codesign_identity().unwrap_or_else(|| "-".to_string());
    let _ = std::process::Command::new("codesign")
        .args([
            "--force",
            "--deep",
            "--sign",
            &sign_identity,
            "--identifier",
            "com.agy.computer-use",
        ])
        .arg(app_dir)
        .status();

    // Maintain compatibility symlink ~/.gemini/agy-computer-use/bin/agy-computer-use -> AGYComputerUse.app
    if let Some(install_root) = app_dir.parent() {
        let bin_dir = install_root.join("bin");
        let _ = fs::create_dir_all(&bin_dir);
        let compat_link = bin_dir.join("agy-computer-use");
        let _ = fs::remove_file(&compat_link);
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(
                "../AGYComputerUse.app/Contents/MacOS/agy-computer-use",
                &compat_link,
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_codesign_identity() -> Option<String> {
    let out = std::process::Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Prefer any local AGY or Apple Development certificate over ad-hoc so rebuilds never reset TCC!
    for preferred in ["AGY Computer Use", "Apple Development", "Developer ID Application"] {
        for line in stdout.lines() {
            if line.contains(preferred) {
                if let Some(start) = line.find('"') {
                    if let Some(end) = line[start + 1..].find('"') {
                        return Some(line[start + 1..start + 1 + end].to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn default_mcp_config_paths() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(vec![
        home.join(".gemini").join("config").join("mcp_config.json"),
        home.join(".gemini")
            .join("antigravity")
            .join("mcp_config.json"),
        home.join(".gemini")
            .join("antigravity-cli")
            .join("mcp_config.json"),
    ])
}

pub fn default_skill_target_paths() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(vec![
        home.join(".gemini")
            .join("config")
            .join("skills")
            .join("computer-use")
            .join("SKILL.md"),
        home.join(".gemini")
            .join("antigravity")
            .join("skills")
            .join("computer-use")
            .join("SKILL.md"),
    ])
}

pub fn build_mcp_server_entry(bin_path: &Path) -> Value {
    let mut env_map = Map::new();
    if cfg!(target_os = "macos") {
        env_map.insert(
            "PATH".into(),
            Value::String("/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into()),
        );
    }

    let eager_tools = [
        "computer_open_silent",
        "computer_snapshot",
        "computer_run",
        "computer_parallel",
        "computer_annotate",
        "computer_wait_for_user_auth",
        "computer_batch",
        "computer_list_windows",
        "computer_bind_window",
        "computer_watch_window",
        "computer_sessions",
        "computer_tabs",
        "computer_screenshot",
        "computer_click",
        "computer_type",
        "computer_key",
        "computer_scroll",
    ];
    let mut tools_map = Map::new();
    for t in eager_tools {
        tools_map.insert(t.into(), json!({ "eager": true }));
    }

    json!({
        "command": bin_path.to_string_lossy().to_string(),
        "args": ["serve"],
        "env": Value::Object(env_map),
        "timeoutSeconds": 300,
        "tools": Value::Object(tools_map),
    })
}

/// Atomically copy `src_exe` to `dst_bin` and ensure executable permissions.
/// Returns `Ok(true)` if copied, `Ok(false)` if `src_exe` already is `dst_bin`.
pub fn install_binary(src_exe: &Path, dst_bin: &Path) -> Result<bool> {
    if let Some(parent) = dst_bin.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    if dst_bin.exists() {
        if let (Ok(a), Ok(b)) = (fs::canonicalize(src_exe), fs::canonicalize(dst_bin)) {
            if a == b {
                return Ok(false);
            }
        }
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(
        ".{}.tmp.{}",
        dst_bin
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("agy-computer-use"),
        ts
    );
    let tmp_path = dst_bin
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    fs::copy(src_exe, &tmp_path).with_context(|| {
        format!(
            "Failed to copy {} -> {}",
            src_exe.display(),
            tmp_path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))?;
    }

    fs::rename(&tmp_path, dst_bin).with_context(|| {
        format!(
            "Failed to atomically move {} -> {}",
            tmp_path.display(),
            dst_bin.display()
        )
    })?;

    #[cfg(target_os = "macos")]
    write_macos_bundle_metadata_and_sign(dst_bin);

    Ok(true)
}

fn read_skill_markdown(src_exe: &Path) -> String {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("skills").join("computer-use").join("SKILL.md"));
    }
    if let Some(exe_dir) = src_exe.parent() {
        candidates.push(exe_dir.join("skills").join("computer-use").join("SKILL.md"));
        if let Some(p1) = exe_dir.parent() {
            candidates.push(p1.join("skills").join("computer-use").join("SKILL.md"));
            if let Some(p2) = p1.parent() {
                candidates.push(p2.join("skills").join("computer-use").join("SKILL.md"));
            }
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("skills")
            .join("computer-use")
            .join("SKILL.md"),
    );

    for path in candidates {
        if path.is_file() {
            if let Ok(text) = fs::read_to_string(&path) {
                if !text.trim().is_empty() {
                    return text;
                }
            }
        }
    }
    EMBEDDED_SKILL_MD.to_string()
}

pub fn install_skill_files(src_exe: &Path, targets: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let content = read_skill_markdown(src_exe);
    let mut written = Vec::new();
    for dst in targets {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dst, &content)
            .with_context(|| format!("Failed to write SKILL.md to {}", dst.display()))?;
        written.push(dst.clone());
    }
    Ok(written)
}

/// Safely merge `"computer-use"` into an Antigravity `mcp_config.json` without losing other servers.
pub fn merge_mcp_config(cfg_path: &Path, entry: &Value) -> Result<()> {
    if let Some(parent) = cfg_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    let mut root_obj = Map::new();
    if cfg_path.is_file() {
        let raw = fs::read_to_string(cfg_path).unwrap_or_default();
        if !raw.trim().is_empty() {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let backup_name = format!(
                "{}.bak.{}",
                cfg_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("mcp_config.json"),
                ts
            );
            let backup_path = cfg_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(backup_name);
            let _ = fs::copy(cfg_path, backup_path);

            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                root_obj = map;
            }
        }
    }

    let servers = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !servers.is_object() {
        *servers = Value::Object(Map::new());
    }
    if let Value::Object(map) = servers {
        map.insert("computer-use".to_string(), entry.clone());
    }

    let formatted = format!("{}\n", serde_json::to_string_pretty(&Value::Object(root_obj))?);
    fs::write(cfg_path, formatted)
        .with_context(|| format!("Failed to write {}", cfg_path.display()))?;
    Ok(())
}

pub fn detect_browser_binary() -> Option<String> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Arc.app/Contents/MacOS/Arc",
        ]
    } else if cfg!(target_os = "windows") {
        &[
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        ]
    } else {
        &[
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ]
    };

    for c in candidates {
        if Path::new(c).is_file() {
            return Some((*c).to_string());
        }
    }
    None
}

pub fn run_install(
    platform: Option<&Arc<dyn PlatformBackend>>,
    skip_doctor: bool,
    custom_config_path: Option<PathBuf>,
) -> Result<()> {
    let current_exe = std::env::current_exe().context("Failed to locate current executable")?;
    let install_bin = default_install_bin_path()?;
    let copied = install_binary(&current_exe, &install_bin)?;
    #[cfg(target_os = "macos")]
    if !copied {
        write_macos_bundle_metadata_and_sign(&install_bin);
    }

    let entry = build_mcp_server_entry(&install_bin);
    let cfg_paths = if let Some(custom) = custom_config_path {
        vec![custom]
    } else {
        default_mcp_config_paths()?
    };

    for cfg in &cfg_paths {
        merge_mcp_config(cfg, &entry)?;
    }

    let skill_targets = default_skill_target_paths()?;
    let installed_skills = install_skill_files(&current_exe, &skill_targets)?;

    println!("====================================================================");
    println!("  AGY Computer Use v{VERSION} (Pure Rust Single-Binary) Installed!");
    println!(
        "  Binary    : {} ({})",
        install_bin.display(),
        if copied { "updated" } else { "already in place" }
    );
    for cfg in &cfg_paths {
        println!("  MCP Config: {}", cfg.display());
    }
    for skill in &installed_skills {
        println!("  Skill     : {}", skill.display());
    }
    println!("  Runtime   : Pure Rust native binary (ZERO Python, ZERO venv)");
    println!("====================================================================");

    if !skip_doctor {
        if let Some(p) = platform {
            let _ = run_doctor(p)?;
        }
    }
    Ok(())
}

pub fn run_doctor(platform: &Arc<dyn PlatformBackend>) -> Result<bool> {
    println!("\n[AGY Computer Use v{VERSION} Doctor]");
    let perms = platform.permissions_status();
    let sc_access = perms
        .get("sc_access")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ax_access = perms
        .get("ax_access")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    println!(
        "  OS / Arch  : {} / {} (backend: {})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        platform.name()
    );
    println!("  Permissions: sc_access={sc_access}, ax_access={ax_access}");
    println!(
        "  CDP Browser: {}",
        detect_browser_binary().unwrap_or_else(|| "not found (native desktop mode still works)".into())
    );

    let monitors = platform.list_monitors();
    println!("  Monitors   : {}", monitors.len());
    for m in &monitors {
        println!(
            "    • Display #{}: physical={}x{}, logical={:.0}x{:.0}, scale={:.2}x",
            m.index, m.width, m.height, m.logical_width, m.logical_height, m.scale_x
        );
    }

    let windows = platform.list_windows();
    println!("  Windows    : {} visible", windows.len());
    for w in windows.iter().take(5) {
        println!(
            "    • [{}] {} ({}x{}, wid={}, pid={})",
            w.app, w.title, w.width, w.height, w.window_id, w.pid
        );
    }

    if cfg!(target_os = "macos") && (!sc_access || !ax_access) {
        println!(
            "  WARNING: macOS permissions incomplete (sc_access={sc_access}, ax_access={ax_access}).\n\
             Grant Screen Recording & Accessibility in System Settings -> Privacy & Security."
        );
    }

    let cap_opts = CaptureOptions {
        window_id: None,
        monitor: 1,
        max_dim: 1280,
        quality: 74,
        draw_grid: true,
        draw_cursor: true,
        cursor_x: 500,
        cursor_y: 500,
        is_silent: false,
        marker: None,
        crop: None,
        if_changed_since_hash: None,
    };

    let capture_ok = match platform.capture(&cap_opts) {
        Ok(res) => {
            let kb = (res.jpeg_base64.len() * 3) / 4 / 1024;
            println!(
                "  Capture OK : {}x{} (~{} KB) in {:.2} ms (hash={}, source={})",
                res.image_width, res.image_height, kb, res.capture_ms, res.frame_hash, res.source
            );
            !res.jpeg_base64.is_empty()
        }
        Err(e) => {
            println!("  Capture ERR: {e}");
            false
        }
    };

    Ok(sc_access && capture_ok)
}

pub fn run_bench(platform: &Arc<dyn PlatformBackend>) -> Result<()> {
    println!("====================================================================");
    println!(
        "  AGY Computer Use v{VERSION} Pure Rust Live Benchmark ({})",
        platform.name()
    );
    println!("====================================================================");

    // 1. list_windows latency
    let _ = platform.list_windows();
    let mut lw_times = Vec::with_capacity(5);
    let mut windows = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        windows = platform.list_windows();
        lw_times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let lw_avg = lw_times.iter().sum::<f64>() / lw_times.len() as f64;
    let lw_min = lw_times.iter().cloned().fold(f64::INFINITY, f64::min);
    println!(
        "[1] list_windows        : avg={:.2} ms, min={:.2} ms ({} windows)",
        lw_avg,
        lw_min,
        windows.len()
    );

    // Pick a good target window for single-window hot capture
    let usable_windows: Vec<_> = windows
        .iter()
        .filter(|w| w.width >= 240 && w.height >= 160)
        .cloned()
        .collect();
    let target_win = usable_windows.first().cloned();
    let target_wid = target_win.as_ref().map(|w| w.window_id.clone());

    // 2. Hot ScreenCaptureKit capture (grid + JPEG + base64)
    let _ = platform.warm_stream(target_wid.as_deref(), 1);
    let base_opts = CaptureOptions {
        window_id: target_wid.clone(),
        monitor: 1,
        max_dim: 1280,
        quality: 74,
        draw_grid: true,
        draw_cursor: true,
        cursor_x: 500,
        cursor_y: 500,
        is_silent: target_wid.is_some(),
        marker: None,
        crop: None,
        if_changed_since_hash: None,
    };
    // Warmup frames so stream ring buffer & grid cache are hot
    let mut last_hash = String::new();
    let mut last_dims = (0u32, 0u32);
    let mut last_kb = 0usize;
    let mut last_src = String::new();
    for _ in 0..3 {
        if let Ok(r) = platform.capture(&base_opts) {
            last_hash = r.frame_hash;
            last_dims = (r.image_width, r.image_height);
            last_kb = (r.jpeg_base64.len() * 3) / 4 / 1024;
            last_src = r.source;
        }
    }

    let mut hot_times = Vec::with_capacity(10);
    for _ in 0..10 {
        let t0 = Instant::now();
        match platform.capture(&base_opts) {
            Ok(r) => {
                hot_times.push(t0.elapsed().as_secs_f64() * 1000.0);
                last_hash = r.frame_hash;
                last_dims = (r.image_width, r.image_height);
                last_kb = (r.jpeg_base64.len() * 3) / 4 / 1024;
                last_src = r.source;
            }
            Err(e) => {
                println!("[2] hot_capture         : ERROR ({e})");
                break;
            }
        }
    }
    if !hot_times.is_empty() {
        let avg = hot_times.iter().sum::<f64>() / hot_times.len() as f64;
        let min = hot_times.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = hot_times.iter().cloned().fold(0.0f64, f64::max);
        let label = target_win
            .as_ref()
            .map(|w| w.display_name())
            .unwrap_or_else(|| "Display #1".into());
        println!(
            "[2] hot_capture (10x)   : avg={:.2} ms, min={:.2} ms, max={:.2} ms | {}x{} (~{} KB, src={}, target={})",
            avg, min, max, last_dims.0, last_dims.1, last_kb, last_src, label
        );
    }

    // 3. if_changed unchanged skip latency
    if !last_hash.is_empty() {
        let skip_opts = CaptureOptions {
            if_changed_since_hash: Some(last_hash.clone()),
            ..base_opts.clone()
        };
        let mut skip_times = Vec::with_capacity(10);
        let mut unchanged_hits = 0usize;
        for _ in 0..10 {
            let t0 = Instant::now();
            if let Ok(r) = platform.capture(&skip_opts) {
                skip_times.push(t0.elapsed().as_secs_f64() * 1000.0);
                if r.unchanged {
                    unchanged_hits += 1;
                }
            }
        }
        if !skip_times.is_empty() {
            let avg = skip_times.iter().sum::<f64>() / skip_times.len() as f64;
            let min = skip_times.iter().cloned().fold(f64::INFINITY, f64::min);
            println!(
                "[3] if_changed skip     : avg={:.2} ms, min={:.2} ms ({}/{} unchanged hits)",
                avg,
                min,
                unchanged_hits,
                skip_times.len()
            );
        }
    }

    // 4. 10-way parallel real window capture
    let lanes: Vec<Option<String>> = if !usable_windows.is_empty() {
        (0..10)
            .map(|i| Some(usable_windows[i % usable_windows.len()].window_id.clone()))
            .collect()
    } else {
        vec![None; 10]
    };

    // Pre-warm unique streams so this benchmarks steady-state 10-way parallel execution
    let mut warmed = HashSet::new();
    for wid in &lanes {
        if warmed.insert(wid.clone()) {
            let _ = platform.warm_stream(wid.as_deref(), 1);
            let warm_opts = CaptureOptions {
                window_id: wid.clone(),
                is_silent: wid.is_some(),
                ..base_opts.clone()
            };
            let _ = platform.capture(&warm_opts);
        }
    }

    let par_t0 = Instant::now();
    let par_results: Vec<Result<CaptureResult>> = std::thread::scope(|s| {
        let handles: Vec<_> = lanes
            .iter()
            .map(|wid| {
                let backend = Arc::clone(platform);
                let opts = CaptureOptions {
                    window_id: wid.clone(),
                    is_silent: wid.is_some(),
                    ..base_opts.clone()
                };
                s.spawn(move || backend.capture(&opts))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("worker panic"))))
            .collect()
    });
    let par_wall_ms = par_t0.elapsed().as_secs_f64() * 1000.0;
    let par_ok = par_results
        .iter()
        .filter(|r| matches!(r, Ok(c) if !c.jpeg_base64.is_empty()))
        .count();
    let distinct_wids = warmed.len();
    println!(
        "[4] 10-way parallel cap : wall={:.2} ms ({:.2} ms/lane) | {}/10 ok ({} distinct targets)",
        par_wall_ms,
        par_wall_ms / 10.0,
        par_ok,
        distinct_wids
    );

    // 5. Native AX + Vision OCR snapshot (prefer WeChat if open, else first usable window)
    let ocr_target = usable_windows
        .iter()
        .find(|w| {
            let app = w.app.to_ascii_lowercase();
            app.contains("wechat") || w.app.contains("微信")
        })
        .or_else(|| usable_windows.first())
        .cloned();

    if let Some(w) = ocr_target {
        let t1 = Instant::now();
        let snap1 = platform.ax_snapshot(&w.window_id, 55, false);
        let ms1 = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        let snap2 = platform.ax_snapshot(&w.window_id, 55, false);
        let ms2 = t2.elapsed().as_secs_f64() * 1000.0;

        let sample_labels: Vec<String> = snap1
            .elements
            .iter()
            .filter(|e| !e.name.trim().is_empty())
            .take(5)
            .map(|e| {
                let clean: String = e.name.trim().chars().take(16).collect();
                format!("@{}({})", e.ref_id, clean)
            })
            .collect();

        println!(
            "[5] AX+OCR snapshot     : 1st={:.2} ms (src={}, elems={}, ocr={}, cached={}) | 2nd={:.2} ms (cached={})",
            ms1,
            snap1.source,
            snap1.elements.len(),
            snap1.ocr_used,
            snap1.ocr_cached,
            ms2,
            snap2.ocr_cached
        );
        println!(
            "    target={} | sample=[{}]",
            w.display_name(),
            sample_labels.join(", ")
        );
    } else {
        println!("[5] AX+OCR snapshot     : skipped (no visible windows)");
    }

    println!("====================================================================");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agy_installer_test_{label}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_build_entry_is_pure_rust() {
        let bin = Path::new("/tmp/agy-computer-use");
        let entry = build_mcp_server_entry(bin);
        assert_eq!(entry["command"], "/tmp/agy-computer-use");
        assert_eq!(entry["args"], json!(["serve"]));
        let serialized = entry.to_string().to_ascii_lowercase();
        assert!(!serialized.contains("python"));
    }

    #[test]
    fn test_merge_mcp_config_preserves_existing_servers() {
        let dir = unique_temp_dir("merge");
        let cfg = dir.join("mcp_config.json");
        fs::write(
            &cfg,
            r#"{"mcpServers":{"other-server":{"command":"/usr/bin/true","args":[]}},"customKey":42}"#,
        )
        .unwrap();

        let entry = build_mcp_server_entry(Path::new("/opt/agy/agy-computer-use"));
        merge_mcp_config(&cfg, &entry).unwrap();

        let loaded: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(loaded["customKey"], 42);
        assert_eq!(loaded["mcpServers"]["other-server"]["command"], "/usr/bin/true");
        assert_eq!(
            loaded["mcpServers"]["computer-use"]["command"],
            "/opt/agy/agy-computer-use"
        );
        assert_eq!(loaded["mcpServers"]["computer-use"]["args"], json!(["serve"]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_install_binary_copies_atomically() {
        let dir = unique_temp_dir("copy");
        let src = dir.join("src_bin");
        let dst = dir.join("nested").join("agy-computer-use");
        fs::write(&src, b"fake-binary-bytes").unwrap();

        let copied = install_binary(&src, &dst).unwrap();
        assert!(copied);
        assert_eq!(fs::read(&dst).unwrap(), b"fake-binary-bytes");

        // Self-copy check returns false
        let copied_again = install_binary(&dst, &dst).unwrap();
        assert!(!copied_again);

        let _ = fs::remove_dir_all(&dir);
    }
}
