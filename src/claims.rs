pub const TOOL_LINES: [(&str, &str); 5] = [
    ("list_windows", "visible top-level windows (hwnd/pid/exe/title/rects/dpi); never changes focus"),
    ("elements", "structured UI elements for one locked window; each entry carries ref and fp"),
    ("screenshot", "window or region capture (jpeg by default) with a compact coordinate map; never activates the window"),
    ("do", "lite batch (invoke/click/type/key/set_value/move_window/resize_window/wait_for) against one locked target"),
    ("ocr", "native Windows OCR read or explicitly armed per-window watcher (read/watch/latest/wait_for/stop/list); no activation, no disk writes, bounded in-memory ring"),
];

pub const COORD_RULE: &str = "do x/y under a target are client pixels, except move_window/resize_window, which take screen pixels; elements and list_windows rects are screen pixels; a screenshot pixel maps with screen_x = source.x + round((img_x + 0.5) * source.w / image.w) and the same for y";

pub const ERROR_CODES: &[&str] = &[
    "ambiguous_target",
    "ambiguous_window",
    "background_unavailable",
    "bad_coordinates",
    "bad_action",
    "bad_fmt",
    "bad_out",
    "bad_region",
    "bad_target",
    "bad_window",
    "burst_budget_exceeded",
    "cancelled",
    "capture_failed",
    "capture_timeout",
    "capture_unavailable",
    "empty_crop",
    "expect_fp_required",
    "internal",
    "no_cursor_policy",
    "no_foreground_policy",
    "ocr_language",
    "ocr_timeout",
    "ocr_unavailable",
    "offscreen_element",
    "quality_clamped",
    "quality_ignored",
    "size_mismatch",
    "stale_ref",
    "target_gone",
    "target_required",
    "uia_timeout",
    "unsupported_verb",
    "uipi_blocked",
    "window_minimized",
];

pub const REFUSALS: &[(&str, &str, &str)] = &[
    ("invoke", "pattern", "target_required"),
    ("click", "posted", "no_cursor_policy"),
    ("click", "pattern", "target_required"),
    ("type", "posted", "target_required"),
    ("key", "posted", "target_required"),
    ("set_value", "refused", "background_unavailable"),
    ("move_window", "posted", "target_required"),
    ("resize_window", "posted", "target_required"),
    ("wait_for", "read", ""),
];

pub const LIMITS: &[(&str, &str)] = &[
    (
        "bursts",
        "a burst is not atomic across a service restart: actions already sent are not undone, so keep bursts short and idempotent",
    ),
    (
        "ok_vs_effect",
        "`ok` means the action was delivered, never that the target acted: read `effect` for what actually happened",
    ),
    (
        "fp_scope",
        "`fp` is identity, never state: rect, text and control state (checked, selected, expanded, range) do not participate, so an fp match means the same control properties (role, name, auto_id, invokable) and not the same condition - and not uniqueness either: a replacement control carrying those same four properties hashes the same, so a match never proves the control is the one you saw; a state-sensitive action needs a readback (effect, satisfied_by), never a fingerprint",
    ),
    (
        "wait_for",
        "`satisfied` is the condition's verdict and `ok` is the action's delivery: a timed-out wait_for reports satisfied:false with ok:true",
    ),
    (
        "clipboard",
        "clipboard_get is not a lite verb: it is refused with unsupported_verb and never reads the clipboard",
    ),
    (
        "pointer",
        "the pointer is never in the pixels",
    ),
    (
        "ime",
        "IME, dead-key and AltGr composition are not supported: there is no composition path on posted WM_CHAR",
    ),
    (
        "touch",
        "touch, pen and stylus input are not supported: there is no schema surface and no way to synthesize it in the background",
    ),
    (
        "drag_and_drop",
        "cross-window drag-and-drop is not supported: drag is three posted messages to one window",
    ),
    (
        "clamping",
        "a point outside the target client rect is posted into client message space and lands nowhere",
    ),
    (
        "hdr",
        "captures are SDR-composited, untagged bytes: there is no HDR or wide-gamut conversion",
    ),
    (
        "raw_input",
        "an app reading raw input (DirectInput) ignores posted messages and cannot be driven",
    ),
    (
        "elevation",
        "an elevated target cannot be driven: the refusal is typed and the server never elevates itself",
    ),
    (
        "ocr_capture",
        "OCR reads only a locked window via PrintWindow with no foreground crop fallback, or an explicit desktop region; it never activates the window, writes disk, or downloads models, and per-window watchers exist only after ocr action watch with a bounded in-memory ring",
    ),
    (
        "ocr_language",
        "an explicit ocr language must be installed; omitted language uses user profile languages and falls back to the first installed recognizer, with absence reported as ocr_unavailable and deadlines as ocr_timeout",
    ),
];

pub fn instructions() -> String {
    "puppet desktop-control MCP (Windows). Lock one target window per call, revalidated before every action; no focus steal, no pointer move, no clipboard write, and no foreground fallback; the pointer is never in the pixels. Native OCR reads a locked window or explicit region only on request; watchers arm only via ocr action watch and never use disk or model downloads.\nCoordinates: do x/y under a target are client pixels, except move_window/resize_window, which take screen pixels; elements and list_windows rects are screen pixels; a screenshot pixel maps with screen_x = source.x + round((img_x + 0.5) * source.w / image.w) and the same for y.".to_string()
}
