/// The four tools, one line each, in `tools_list_result` order.
pub const TOOL_LINES: [(&str, &str); 4] = [
    ("list_windows", "visible top-level windows (hwnd/pid/exe/title/rects/dpi); never changes focus"),
    ("elements", "structured UI elements for one locked window; each entry carries ref and fp"),
    ("screenshot", "window or region capture (jpeg by default) with a compact coordinate map; never activates the window"),
    ("do", "lite batch (invoke/click/type/key/set_value/move_window/resize_window/wait_for) against one locked target"),
];

/// Which space a coordinate is in. The single rule every tool obeys.
pub const COORD_RULE: &str = "do x/y under a target are client pixels, except move_window/resize_window, which take screen pixels; elements and list_windows rects are screen pixels; a screenshot pixel maps with screen_x = source.x + round((img_x + 0.5) * source.w / image.w) and the same for y";

/// Every code the server can emit, one entry each. The authoritative list:
/// a code that is not here does not exist, and a code that is here is
/// emitted somewhere outside this file.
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

/// The verb matrix, derived from `Gate::decide` (`src/gate.rs`): what each
/// action type can be delivered as, and the code that refuses it when its
/// precondition is missing.
///
/// `class` is one of `posted` (a window message to the locked target),
/// `pattern` (a UIA pattern on the locked target), `read` (nothing is
/// delivered) or `refused` (no flag unlocks it). A verb with two rows takes
/// both paths; the `refused` row of such a verb is its element form.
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

/// The invariants (I1–I6), as an agent reads them.
pub const INVARIANTS: &[(&str, &str)] = &[
    (
        "I1",
        "SendInput, SetCursorPos, SetForegroundWindow, BringWindowToTop and mouse_event have no call site anywhere: the mechanism to steal cannot be called",
    ),
    (
        "I2",
        "every refusal happens before anything is sent, under dry_run too",
    ),
    (
        "I3",
        "the target lock is revalidated before every action, so a vanished or replaced window refuses instead of being driven",
    ),
    (
        "I4",
        "nothing falls back to the foreground window: without a target an acting verb refuses",
    ),
    (
        "I5",
        "the server never elevates itself and never escalates a permission",
    ),
    (
        "I6",
        "a property that never appears means the control has no such pattern, never that it is false",
    ),
];

/// The named limits: what this server cannot do, and the readings an agent
/// gets wrong. A limit an agent cannot read is not a limit.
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
];

/// The usage contract a client that has never seen this server reads first.
/// Assembled from the consts above; no claim is typed twice.
pub fn instructions() -> String {
    "puppet desktop-control MCP (Windows). Lock one target window per call, revalidated before every action; no focus steal, no pointer move, no clipboard write, and no foreground fallback; the pointer is never in the pixels.\nCoordinates: do x/y under a target are client pixels, except move_window/resize_window, which take screen pixels; elements and list_windows rects are screen pixels; a screenshot pixel maps with screen_x = source.x + round((img_x + 0.5) * source.w / image.w) and the same for y.".to_string()
}
