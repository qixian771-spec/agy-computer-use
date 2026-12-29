#ifndef AGY_MACOS_PAL_H
#define AGY_MACOS_PAL_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// ============================================================================
// Lifecycle & Memory Management
// ============================================================================

/// Initialize macOS PAL singletons and asynchronously prewarm Apple Vision OCR Rev 2.
/// Safe to call multiple times from any thread (dispatch_once).
void agy_pal_init(void);

/// Stop all active ScreenCaptureKit streams cleanly.
void agy_pal_shutdown(void);

/// Free a UTF-8 C string returned by any agy_*_json() function or AgyCaptureResult.error.
void agy_free_str(char *ptr);

/// Free a byte buffer returned by AgyCaptureResult.jpeg_data.
void agy_free_buf(uint8_t *ptr);

// ============================================================================
// High-Speed ScreenCaptureKit 12-Stream Capture Structures
// ============================================================================

typedef struct {
    uint32_t window_id;                  // 0 = capture display monitor
    uint32_t monitor;                    // 1-indexed monitor when window_id == 0
    uint32_t max_dim;                    // longest edge clamp (e.g. 1280)
    double quality;                      // JPEG quality 0.35..0.95
    bool draw_grid;                      // blit cached 0..1000 cyan grid (<0.5ms)
    bool draw_cursor;                    // draw cursor crosshair
    int32_t cursor_x;                    // 0..1000 normalized
    int32_t cursor_y;                    // 0..1000 normalized
    bool is_silent;                      // cyan vs crimson cursor ring
    bool has_marker;                     // optional last-action emerald ring
    int32_t marker_x;                    // 0..1000 normalized
    int32_t marker_y;                    // 0..1000 normalized
    bool has_crop;                       // optional normalized ROI crop
    double crop[4];                      // [x1, y1, x2, y2] in 0..1000
    const char *if_changed_since_hash;   // optional previous frame_hash for ~0.05ms skip
} AgyCaptureOptions;

typedef struct {
    bool ok;
    bool unchanged;
    uint8_t *jpeg_data;                  // heap buffer; free with agy_free_buf()
    size_t jpeg_len;
    uint32_t image_width;
    uint32_t image_height;
    uint32_t logical_width;
    uint32_t logical_height;
    double capture_ms;
    char frame_hash[32];                 // 16-hex-char FNV-1a tile hash
    char source[32];                     // "sck_stream_hot" | "sck_stream_wait" | "sck_oneshot"
    uint8_t tiles[144];                  // 16x9 mean luma tile signature
    bool has_tiles;
    char *error;                         // heap string on failure; free with agy_free_str()
} AgyCaptureResult;

// ============================================================================
// Window Inventory & Visibility (Zero-osascript)
// ============================================================================

/// Returns JSON array of WindowInfo objects. Caller frees with agy_free_str().
char *agy_list_windows_json(void);

/// Returns JSON object for a single WindowInfo, or NULL if not found. Caller frees with agy_free_str().
char *agy_get_window_json(uint32_t window_id);

/// Show/focus window (watch=true) or return focus to previous/Antigravity app (watch=false).
bool agy_set_visibility(int32_t pid, uint32_t window_id, bool watch);

// ============================================================================
// ScreenCaptureKit Multi-Stream Pool & Zero-Poll Change Detection
// ============================================================================

/// Pre-warm an event-driven SCStream ring buffer slot for a window (window_id > 0) or monitor.
bool agy_warm_stream(uint32_t window_id, uint32_t monitor);

/// Stop all SCStream slots immediately.
void agy_stop_all_streams(void);

/// Number of currently active SCStream slots (0..12).
int32_t agy_active_stream_count(void);

/// Capture a frame (hot ring buffer ~3-5ms, unchanged skip ~0.05ms, cold one-shot + async warm).
void agy_capture(const AgyCaptureOptions *opts, AgyCaptureResult *out_res);

/// Returns JSON `{"ok":true,"frame_hash":"...","tiles":[...]}` or `{"ok":false,...}`.
char *agy_frame_sig_json(uint32_t window_id, uint32_t monitor);

/// Zero-poll NSCondition-backed visual change wait.
/// Returns JSON `{"ok":true,"changed":bool,"elapsed_ms":f64,"frame_hash":"...","diff_pct":f64,"source":"..."}`.
char *agy_wait_change_json(
    uint32_t window_id,
    uint32_t monitor,
    const char *baseline_hash,
    const uint8_t *baseline_tiles,
    size_t baseline_tiles_len,
    double timeout_ms,
    double min_change_pct,
    double settle_ms
);

// ============================================================================
// Deep AXUIElement + Apple Vision OCR Revision 2 Hybrid
// ============================================================================

/// Returns JSON snapshot with elements, ax_hash, frame_hash, focused_ref, ocr_used, ocr_cached, elapsed_ms.
char *agy_ax_snapshot_json(
    int32_t pid,
    uint32_t window_id,
    bool has_bounds,
    double bx,
    double by,
    double bw,
    double bh,
    int32_t max_items,
    bool include_static_text,
    int32_t max_depth,
    bool ocr_fallback
);

/// Performs AXPress/AXConfirm/AXSetValue/AXShowMenu or CGEventPostToPid/stealth fallback.
/// Returns JSON result matching SemanticActResult fields.
char *agy_ax_act_json(
    int32_t pid,
    uint32_t window_id,
    bool has_bounds,
    double bx,
    double by,
    double bw,
    double bh,
    const char *ref_str,
    const char *query,
    const char *role_filter,
    const char *action,
    const char *text,
    bool clear_first,
    bool press_enter,
    bool allow_stealth_fallback
);

// ============================================================================
// Silent Per-Window Input (CGEventPostToPid + Optional 35ms Micro-Stealth Tap)
// ============================================================================

bool agy_silent_click(
    int32_t pid,
    uint32_t window_id,
    double screen_x,
    double screen_y,
    const char *button,
    int32_t clicks,
    bool stealth
);
bool agy_silent_move(int32_t pid, double screen_x, double screen_y);
bool agy_silent_scroll(int32_t pid, const char *direction, int32_t ticks);
bool agy_silent_drag(int32_t pid, double x1, double y1, double x2, double y2);
bool agy_silent_key(int32_t pid, uint32_t window_id, const char *keys, bool stealth);
bool agy_silent_type(
    int32_t pid,
    uint32_t window_id,
    bool has_xy,
    double screen_x,
    double screen_y,
    const char *text,
    bool clear_first,
    bool press_enter,
    bool stealth
);

// ============================================================================
// Displays, Cursor & Foreground Desktop HID Input (kCGHIDEventTap)
// ============================================================================

/// Returns JSON array of MonitorGeometry objects. Caller frees with agy_free_str().
char *agy_list_monitors_json(void);

/// Query current physical mouse cursor position in Quartz logical desktop coordinates.
void agy_cursor_pos(int32_t *out_x, int32_t *out_y);

bool agy_fg_click(double x, double y, const char *button, int32_t clicks);
bool agy_fg_move(double x, double y);
bool agy_fg_scroll(double x, double y, const char *direction, int32_t ticks);
bool agy_fg_drag(double sx, double sy, double ex, double ey);
bool agy_fg_key(const char *keys);
bool agy_fg_type(const char *text, bool clear_first, bool press_enter);

// ============================================================================
// Safety, Permissions & In-Process MacBook Notch Dynamic Island HUD Daemon
// ============================================================================

/// Non-blocking check for global Ctrl+Alt+Q stop hotkey.
bool agy_check_global_stop_hotkey(void);

/// Returns JSON `{"platform":"macos","sc_access":bool,"ax_access":bool,"active_streams":i32,"max_parallel_streams":12,"ok":bool}`.
char *agy_permissions_status_json(void);

/// Run the full MacBook Notch Dynamic Island HUD + Guide Annotation + Double-Esc daemon in-process.
/// Blocks on NSApp runloop until exit. Returns process exit code (0 on clean exit).
int32_t agy_run_hud_daemon(uint16_t port, int32_t demo);

#ifdef __cplusplus
}
#endif

#endif // AGY_MACOS_PAL_H
