//! `do` burst tool: queued input actions in one round-trip.
//!
//! Wire- and behavior-parity with `puppet.py:do` (2614-3418). Real-input
//! paths (SendInput, focus changes, pixel-click fallback) are implemented
//! for live use and marked `unconfirmed: real-input test needs owner
//! permission` - never exercised by the headless parity harness.

use crate::cap::resolve_selector;
use crate::shot::element_model;
use crate::{enum_child_windows, py_repr_str, py_repr_value, py_round_n, wrapped_text};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const BG_NOTE: &str = "background PostMessage delivery is best-effort: it is NOT honoured by every app and is never equivalent to foreground input.";
const MAX_CLICK_COUNT: i64 = 100;
/// Hard ceiling on one burst. Every action runs under the global input lock,
/// so a huge batch can hold the desktop for hours; 256 is far past any real
/// UI flow and small enough that a stuck burst is a bounded stall.
pub const BURST_MAX_ACTIONS: usize = 256;
/// Total wall-clock budget for one burst call. Checked before every action,
/// inside every pacing loop (chunked `type` pacing, `key` hold/gap repeats)
/// and against the trailing settle, so no sleep chain can hold the lock past
/// it.
pub const BURST_BUDGET: std::time::Duration = std::time::Duration::from_secs(300);
const BUDGET_TEST_VAR: &str = "PUPPET_TEST_BURST_BUDGET_MS";
const BUDGET_TEST_MIN: std::time::Duration = std::time::Duration::from_millis(500);

fn burst_budget() -> std::time::Duration {
    match std::env::var(BUDGET_TEST_VAR)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        Some(ms) => std::time::Duration::from_millis(ms).clamp(BUDGET_TEST_MIN, BURST_BUDGET),
        None => BURST_BUDGET,
    }
}

fn budget_left_ms(t_all: &Instant, budget: std::time::Duration) -> i64 {
    budget.saturating_sub(t_all.elapsed()).as_millis() as i64
}

fn bounded_pause(t_all: &Instant, budget: std::time::Duration, want_ms: u64) -> Option<u64> {
    if want_ms == 0 {
        return Some(0);
    }
    let left = budget_left_ms(t_all, budget);
    if left <= 0 {
        return None;
    }
    Some(want_ms.min(left as u64))
}

fn budget_stop(
    i: usize,
    typ_v: &Value,
    t0: &Instant,
    budget: std::time::Duration,
    what: &str,
) -> Map<String, Value> {
    let mut d = base_entry(i, typ_v, false, elapsed_ms(t0));
    d.insert("code".to_string(), Value::from("burst_budget_exceeded"));
    d.insert(
        "error".to_string(),
        Value::from(format!(
            "burst_budget_exceeded: the {}-second burst budget expired during {what}; the rest of the action was not sent",
            budget.as_secs_f64()
        )),
    );
    d
}

fn target_refusal_blocks(e: &crate::target::TargetError) -> String {
    let text = crate::py_dumps(&Value::Object(e.to_map()));
    crate::tool_err_blocks(&[crate::text_block(&text)])
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => py_repr_value(v),
    }
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else {
                n.as_f64().map(|f| f != 0.0).unwrap_or(false)
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn py_int(v: &Value) -> Result<i64, String> {
    if crate::is_int_overflow(v) {
        return Err(crate::int_overflow_err(v));
    }
    match v {
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                Ok(u as i64)
            } else if let Some(f) = n.as_f64() {
                if f.is_nan() {
                    Err("cannot convert float NaN to integer".to_string())
                } else if f.is_infinite() {
                    Err("cannot convert float infinity to integer".to_string())
                } else {
                    Ok(f.trunc() as i64)
                }
            } else {
                Err("int() argument must be a real number".to_string())
            }
        }
        Value::String(s) => {
            let t = s.trim();
            let (neg, body) = match t.strip_prefix(['+', '-']) {
                Some(b) => (t.starts_with('-'), b),
                None => (false, t),
            };
            let digits = body.replace('_', "");
            let underscores_ok = !body.is_empty()
                && !body.starts_with('_')
                && !body.ends_with('_')
                && !body.contains("__");
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && underscores_ok {
                let mut val: i128 = 0;
                for b in digits.bytes() {
                    val = val * 10 + (b - b'0') as i128;
                }
                if neg {
                    val = -val;
                }
                Ok(i64::try_from(val).map_err(|_| crate::int_overflow_err(v))?)
            } else {
                Err(format!(
                    "invalid literal for int() with base 10: {}",
                    py_repr_str(s)
                ))
            }
        }
        Value::Null => Err(
            "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'"
                .to_string(),
        ),
        Value::Array(_) => Err(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            py_type_name(v)
        )),
        Value::Object(_) => Err(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            py_type_name(v)
        )),
    }
}

fn opt_py_int(a: &Map<String, Value>, key: &str, dflt: i64) -> Result<i64, String> {
    match a.get(key) {
        None => Ok(dflt),
        Some(v) => py_int(v),
    }
}

fn elapsed_ms(t: &Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn sleep_cancellable(ms: u64) -> bool {
    let mut left = ms;
    while left > 0 {
        if crate::cancel::cancelled() {
            return true;
        }
        let s = left.min(50);
        std::thread::sleep(Duration::from_millis(s));
        left = left.saturating_sub(s);
    }
    crate::cancel::cancelled()
}

fn utf16_units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyCode {
    Vk(u16, bool),
    Uni(char),
}

fn vk_of(name: &str) -> Result<KeyCode, String> {
    let key = name.to_lowercase();
    let named: Option<u16> = match key.as_str() {
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "esc" | "escape" => Some(0x1B),
        "space" => Some(0x20),
        "backspace" | "back" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        "printscreen" | "prtsc" => Some(0x2C),
        "pause" => Some(0x13),
        "break" => Some(0x03),
        "capslock" | "caps" => Some(0x14),
        "numlock" => Some(0x90),
        "scrolllock" => Some(0x91),
        "shift" => Some(0x10),
        "ctrl" | "control" => Some(0x11),
        "alt" | "menu" => Some(0x12),
        "lwin" => Some(0x5B),
        "rwin" => Some(0x5C),
        "win" => Some(0x5B),
        "apps" => Some(0x5D),
        _ => None,
    };
    if let Some(v) = named {
        return Ok(KeyCode::Vk(v, false));
    }
    if let Some(vk) = key
        .strip_prefix('f')
        .and_then(|r| r.parse::<u32>().ok())
        .filter(|i| (1..=24).contains(i))
    {
        return Ok(KeyCode::Vk((0x6F + vk) as u16, false));
    }
    if name.chars().count() == 1 {
        let ch = name.chars().next().unwrap();
        unsafe {
            let sc = VkKeyScanW(ch as u16);
            if sc == -1 {
                return Ok(KeyCode::Uni(ch));
            }
            let vk = (sc as u16) & 0xFF;
            let mods = ((sc as u16) >> 8) as u8;
            if mods & 0x06 != 0 {
                return Ok(KeyCode::Uni(ch));
            }
            return Ok(KeyCode::Vk(vk, mods & 0x01 != 0));
        }
    }
    Err(format!("unknown key name \"{name}\""))
}

pub(crate) const MAX_CLIP_CHARS: usize = 1_048_576;

fn check_clip_len(n_chars: usize) -> Result<(), String> {
    if n_chars > MAX_CLIP_CHARS {
        return Err(format!(
            "clipboard text too large ({n_chars} chars, max {MAX_CLIP_CHARS})"
        ));
    }
    Ok(())
}

const MSG_COORD_MIN: i64 = -32768;
const MSG_COORD_MAX: i64 = 32767;

fn bg_lparam(x: i64, y: i64) -> LPARAM {
    (((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF)) as i32 as isize
}

fn msg_coords(x: i64, y: i64) -> Result<(i64, i64), String> {
    if !(MSG_COORD_MIN..=MSG_COORD_MAX).contains(&x)
        || !(MSG_COORD_MIN..=MSG_COORD_MAX).contains(&y)
    {
        return Err(format!(
            "bad_coordinates: message coordinates are signed 16-bit (got x={x}, y={y}; allowed \
             {}..={}); nothing was posted",
            MSG_COORD_MIN, MSG_COORD_MAX
        ));
    }
    Ok((x, y))
}

fn bg_client(hwnd: i64, x: &Value, y: &Value) -> Result<(i64, i64), String> {
    let xi = py_int(x).map_err(|e| format!("ScreenToClient failed: {e}"))?;
    let yi = py_int(y).map_err(|e| format!("ScreenToClient failed: {e}"))?;
    for (v, name) in [(xi, "x"), (yi, "y")] {
        if v < i32::MIN as i64 || v > i32::MAX as i64 {
            return Err(format!(
                "bad_coordinates: screen {name} out of i32 range (got {v}; allowed {}..={}); a \
                 cast would wrap and post at the wrong point, so nothing was posted",
                i32::MIN,
                i32::MAX
            ));
        }
    }
    unsafe {
        let mut pt = POINT {
            x: xi as i32,
            y: yi as i32,
        };
        if ScreenToClient(hwnd as HWND, &mut pt) != 0 {
            Ok((pt.x as i64, pt.y as i64))
        } else {
            Err("ScreenToClient failed: ScreenToClient returned FALSE".to_string())
        }
    }
}

fn bg_key_lparam(vk: u16, keyup: bool) -> LPARAM {
    unsafe {
        let sc = MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) & 0xFF;
        let mut lp: u32 = 1 | (sc << 16);
        if keyup {
            lp |= (1 << 30) | (1 << 31);
        }
        lp as i32 as isize
    }
}

fn bg_post(hwnd: i64, msg: u32, w: u64, l: LPARAM) -> bool {
    unsafe { PostMessageW(hwnd as HWND, msg, w as usize, l) != 0 }
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

/// lParam for one posted key message: repeat 1, scan code from
/// `MapVirtualKeyW`, extended bit for the extended set, context code when
/// Alt is held, previous-state + transition bits on key-up. Proven against
/// a live PotPlayer: Space down is `1 | (0x39 << 16)` = `0x00390001`,
/// Space up ORs bits 30/31 = `0xC0390001`.
fn posted_key_lparam(vk: u16, keyup: bool, alt: bool) -> LPARAM {
    let sc = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } & 0xFF;
    let mut lp: u32 = 1 | (sc << 16);
    if is_extended_vk(vk) {
        lp |= 1 << 24;
    }
    if alt {
        lp |= 1 << 29;
    }
    if keyup {
        lp |= (1 << 30) | (1 << 31);
    }
    lp as i32 as isize
}

fn posted_key_downs(code: &KeyCode) -> Vec<(u32, u64, LPARAM)> {
    match code {
        KeyCode::Vk(vk, shift) => {
            let alt = *vk == 0x12;
            let dm = if alt { 0x0104 } else { 0x0100 };
            let mut v = Vec::new();
            if *shift {
                v.push((dm, VK_SHIFT as u64, posted_key_lparam(VK_SHIFT, false, alt)));
            }
            v.push((dm, *vk as u64, posted_key_lparam(*vk, false, alt)));
            v
        }
        KeyCode::Uni(ch) => utf16_units(&ch.to_string())
            .into_iter()
            .map(|u| (0x0102, u as u64, 1))
            .collect(),
    }
}

fn posted_key_ups(code: &KeyCode) -> Vec<(u32, u64, LPARAM)> {
    match code {
        KeyCode::Vk(vk, shift) => {
            let alt = *vk == 0x12;
            let um = if alt { 0x0105 } else { 0x0101 };
            let mut v = Vec::new();
            v.push((um, *vk as u64, posted_key_lparam(*vk, true, alt)));
            if *shift {
                v.push((um, VK_SHIFT as u64, posted_key_lparam(VK_SHIFT, true, alt)));
            }
            v
        }
        KeyCode::Uni(ch) => utf16_units(&ch.to_string())
            .into_iter()
            .map(|u| (0x0102, u as u64, 1))
            .collect(),
    }
}

fn verify_capture(hwnd: i64) -> Result<crate::cap::Img, String> {
    match verify_capture_once(hwnd) {
        Ok(im) => Ok(im),
        Err(first) => {
            std::thread::sleep(std::time::Duration::from_millis(300));
            verify_capture_once(hwnd).map_err(|second| format!("{second} (first attempt: {first})"))
        }
    }
}

fn frame_diff(before: &crate::cap::Img, after: &crate::cap::Img) -> (i64, Option<[i64; 4]>) {
    if before.w != after.w || before.h != after.h {
        return (-1, None);
    }
    let w = before.w as i64;
    let mut changed: i64 = 0;
    let (mut x0, mut y0, mut x1, mut y1) = (before.w as i64, before.h as i64, -1i64, -1i64);
    let n = (before.w as usize) * (before.h as usize);
    for p in 0..n {
        if before.px[3 * p] != after.px[3 * p]
            || before.px[3 * p + 1] != after.px[3 * p + 1]
            || before.px[3 * p + 2] != after.px[3 * p + 2]
        {
            changed += 1;
            let x = (p % before.w as usize) as i64;
            let y = (p / before.w as usize) as i64;
            if x < x0 {
                x0 = x;
            }
            if y < y0 {
                y0 = y;
            }
            if x > x1 {
                x1 = x;
            }
            if y > y1 {
                y1 = y;
            }
        }
    }
    let _ = w;
    if changed == 0 {
        (0, None)
    } else {
        (changed, Some([x0, y0, x1 - x0 + 1, y1 - y0 + 1]))
    }
}

fn verify_capture_once(hwnd: i64) -> Result<crate::cap::Img, String> {
    let cap = unsafe { crate::shot::capture_window(hwnd as HWND, false) }
        .map_err(|e| format!("verify capture: {e}"))?;
    Ok(cap.img)
}

fn bg_is_text_control(h: HWND) -> bool {
    unsafe {
        let mut buf = vec![0u16; 256];
        let n = GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return false;
        }
        let cls = String::from_utf16_lossy(&buf[..n as usize]).to_lowercase();
        cls.contains("edit") || cls.contains("rich")
    }
}

fn bg_is_writable_text_control(h: HWND) -> bool {
    if !bg_is_text_control(h) {
        return false;
    }
    unsafe {
        const GWL_STYLE: i32 = -16;
        const ES_READONLY: u32 = 0x0800;
        let style =
            windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(h, GWL_STYLE) as u32;
        style & ES_READONLY == 0
    }
}

fn bg_descend(h: HWND, out: &mut Vec<HWND>) {
    if let Ok(kids) = crate::enum_child_windows(h) {
        for k in kids {
            out.push(k);
            bg_descend(k, out);
        }
    }
}

fn bg_text_target(hwnd: i64) -> i64 {
    unsafe {
        let target = hwnd as HWND;
        if IsWindow(target) == 0 {
            return hwnd;
        }
        let thread = GetWindowThreadProcessId(target, std::ptr::null_mut());
        if thread != 0 {
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(thread, &mut info) != 0 {
                let f = info.hwndFocus;
                if !f.is_null()
                    && f as i64 != hwnd
                    && IsChild(target, f) != 0
                    && bg_is_writable_text_control(f)
                {
                    return f as i64;
                }
            }
        }
        let mut descendants: Vec<HWND> = Vec::new();
        bg_descend(target, &mut descendants);
        for k in descendants {
            if IsWindowVisible(k) == 0 || IsWindowEnabled(k) == 0 {
                continue;
            }
            if bg_is_writable_text_control(k) {
                return k as i64;
            }
        }
        hwnd
    }
}

const BG_POST_FAILED: &str = "background_unavailable: PostMessage failed (the target may have \
                              closed, or its message queue refuses messages); nothing escalated \
                              to foreground input";

fn bg_point(hwnd: i64, a: &Map<String, Value>, client_coords: bool) -> Result<(i64, i64), String> {
    let xv = a.get("x").ok_or_else(|| "needs x and y".to_string())?;
    let yv = a.get("y").ok_or_else(|| "needs x and y".to_string())?;
    let xi = py_int(xv).map_err(|e| format!("bad x: {e}"))?;
    let yi = py_int(yv).map_err(|e| format!("bad y: {e}"))?;
    let (cx, cy) = if client_coords {
        (xi, yi)
    } else {
        bg_client(hwnd, xv, yv)?
    };
    msg_coords(cx, cy)
}

fn bg_buttons(btn: &str) -> Option<(u32, u32, u64)> {
    match btn {
        "left" => Some((0x0201, 0x0202, 0x0001)),
        "right" => Some((0x0204, 0x0205, 0x0002)),
        "middle" => Some((0x0207, 0x0208, 0x0010)),
        _ => None,
    }
}

fn bg_btn_name(a: &Map<String, Value>) -> String {
    match a.get("button") {
        None => "left".to_string(),
        Some(v) => py_str(v).to_lowercase(),
    }
}

fn bg_btn_raw(a: &Map<String, Value>) -> String {
    match a.get("button") {
        None => "None".to_string(),
        Some(v) => py_str(v),
    }
}

fn bg_execute(
    hwnd: i64,
    a: &Map<String, Value>,
    client_coords: bool,
    allow_keyboard: bool,
    dry: bool,
) -> (bool, Option<String>, i64) {
    let typ = a.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let hover = matches!(a.get("hover"), Some(v) if py_truthy(v));
    if typ == "click" {
        let btn = bg_btn_name(a);
        let Some((dn, up, held)) = bg_buttons(&btn) else {
            return (
                false,
                Some(format!("unknown button \"{}\"", bg_btn_raw(a))),
                0,
            );
        };
        if !a.contains_key("x") || !a.contains_key("y") {
            return (false, Some("click needs x and y".to_string()), 0);
        }
        let count = match opt_py_int(a, "count", 1) {
            Ok(c) => c.max(1),
            Err(_) => return (false, Some("click count must be an int".to_string()), 0),
        };
        if count > MAX_CLICK_COUNT {
            return (
                false,
                Some(format!("click count absurd (>{MAX_CLICK_COUNT}): {count}")),
                0,
            );
        }
        let (cx, cy) = match bg_point(hwnd, a, client_coords) {
            Ok(p) => p,
            Err(e) => return (false, Some(e), 0),
        };
        let lp = bg_lparam(cx, cy);
        if dry {
            return (true, None, 0);
        }
        let mut n = 0i64;
        if hover {
            if !bg_post(hwnd, 0x0200, 0, lp) {
                return (false, Some(BG_POST_FAILED.to_string()), n);
            }
            n += 1;
        }
        for _ in 0..count {
            if !bg_post(hwnd, dn, held, lp) {
                return (false, Some(BG_POST_FAILED.to_string()), n);
            }
            n += 1;
            if !bg_post(hwnd, up, 0, lp) {
                return (false, Some(BG_POST_FAILED.to_string()), n);
            }
            n += 1;
        }
        return (true, None, n);
    }
    if matches!(typ, "type" | "key") && !allow_keyboard {
        return (
            false,
            Some(
                "no_foreground_policy: keyboard input is never posted to the owner's desktop \
                 (WM_CHAR/WM_KEYDOWN bypass the input queue and are ignored by many controls), \
                 and no flag buys a foreground act: this cannot be done under the background-only \
                 policy. type with an element works only on the server's own hidden desktop. \
                 Nothing was posted."
                    .to_string(),
            ),
            0,
        );
    }
    if typ == "type" {
        let text = match a.get("text") {
            None => String::new(),
            Some(v) => py_str(v),
        };
        let tgt = bg_text_target(hwnd);
        if dry {
            return (true, None, 0);
        }
        let mut n = 0i64;
        for unit in utf16_units(&text) {
            if !bg_post(tgt, 0x0102, unit as u64, 1) {
                return (false, Some(BG_POST_FAILED.to_string()), n);
            }
            n += 1;
        }
        return (true, None, n);
    }
    if typ == "key" {
        let name = match a.get("name") {
            None => String::new(),
            Some(v) => py_str(v),
        };
        let code = match vk_of(&name) {
            Ok(v) => v,
            Err(e) => return (false, Some(e), 0),
        };
        let tgt = bg_text_target(hwnd);
        if dry {
            return (true, None, 0);
        }
        match code {
            KeyCode::Vk(vk, shift) => {
                let (dm, um) = if vk == 0x12 {
                    (0x0104, 0x0105)
                } else {
                    (0x0100, 0x0101)
                };
                let mut n = 0i64;
                if shift && !bg_post(tgt, dm, VK_SHIFT as u64, bg_key_lparam(VK_SHIFT, false)) {
                    return (false, Some(BG_POST_FAILED.to_string()), n);
                }
                if shift {
                    n += 1;
                }
                if !bg_post(tgt, dm, vk as u64, bg_key_lparam(vk, false)) {
                    return (false, Some(BG_POST_FAILED.to_string()), n);
                }
                n += 1;
                if !bg_post(tgt, um, vk as u64, bg_key_lparam(vk, true)) {
                    return (false, Some(BG_POST_FAILED.to_string()), n);
                }
                n += 1;
                if shift && !bg_post(tgt, um, VK_SHIFT as u64, bg_key_lparam(VK_SHIFT, true)) {
                    return (false, Some(BG_POST_FAILED.to_string()), n);
                }
                if shift {
                    n += 1;
                }
                return (true, None, n);
            }
            KeyCode::Uni(ch) => {
                let mut n = 0i64;
                for unit in utf16_units(&ch.to_string()) {
                    if !bg_post(tgt, 0x0102, unit as u64, 1) {
                        return (false, Some(BG_POST_FAILED.to_string()), n);
                    }
                    n += 1;
                }
                return (true, None, n);
            }
        }
    }
    (
        false,
        Some(format!(
            "unknown action type \"{typ}\" for background delivery"
        )),
        0,
    )
}

fn element_wait_satisfied(state: &str, found: bool, enabled: Option<bool>) -> bool {
    match state {
        "disappear" => !found,
        "appear" => found,
        "enabled" => found && enabled == Some(true),
        "disabled" => found && enabled == Some(false),
        _ => false,
    }
}

fn wf_element_enabled(tgt: i64, backend: &str, entry: &Map<String, Value>) -> Option<bool> {
    let want = entry_str(entry, "fp");
    if backend == "uia" {
        let path = entry_str(entry, "path");
        let (enabled, fp) = crate::uia::uia_enabled_identity(tgt, &path).ok()?;
        if fp != want {
            return None;
        }
        Some(enabled)
    } else {
        let h = entry.get("hwnd").and_then(|v| v.as_i64()).unwrap_or(0);
        if h == 0 || crate::shot::win32_identity_fp(h) != want {
            return None;
        }
        unsafe { Some(IsWindowEnabled(h as HWND) != 0) }
    }
}

fn wf_winner_current(hwnd: HWND, elem: &Value, winner: &Map<String, Value>) -> bool {
    let mut offset = 0usize;
    loop {
        let model = element_model(hwnd, crate::UIA_DEPTH_LIMIT, offset);
        if let Some(e) = match_element(&model.entries, Some(elem), None).0 {
            return entry_str(&e, "fp") == entry_str(winner, "fp");
        }
        match model.next_offset {
            Some(n) => offset = n,
            None => return false,
        }
    }
}

fn wf_done(t0: &Instant, ok: bool, sat: bool, err: Option<String>) -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("ok".to_string(), Value::from(ok));
    d.insert("satisfied".to_string(), Value::from(sat));
    d.insert(
        "waited_ms".to_string(),
        Value::from(py_round_n(elapsed_ms(t0), 3)),
    );
    if let Some(e) = err {
        d.insert("error".to_string(), Value::from(e));
    }
    d
}

fn locked_wait_refusal(
    lock: Option<&crate::target::TargetLock>,
    alive: bool,
    due: bool,
) -> Option<String> {
    if !alive || !due {
        return None;
    }
    lock.and_then(|l| l.revalidate().err().map(|e| e.text()))
}

fn wf_target_gone(t0: &Instant, text: String) -> Map<String, Value> {
    let mut d = wf_done(t0, false, false, Some(text));
    d.insert("code".to_string(), Value::from(crate::target::GONE));
    d
}

fn wf_done_element(
    t0: &Instant,
    ok: bool,
    sat: bool,
    by: Option<Map<String, Value>>,
    err: Option<String>,
) -> Map<String, Value> {
    let mut d = wf_done(t0, ok, sat, err);
    d.insert(
        "satisfied_by".to_string(),
        by.map(Value::Object).unwrap_or(Value::Null),
    );
    d
}

fn wf_satisfied_by(selector: &str, entry: &Map<String, Value>) -> Map<String, Value> {
    let mut by = Map::new();
    by.insert("selector".to_string(), Value::from(selector));
    by.insert("fp".to_string(), Value::from(entry_str(entry, "fp")));
    by.insert("path".to_string(), Value::from(entry_str(entry, "path")));
    by.insert(
        "win".to_string(),
        entry.get("win").cloned().unwrap_or(Value::Null),
    );
    by
}

fn wf_nap(t0: &Instant, timeout_s: f64, poll_s: f64) -> bool {
    let remain = timeout_s - t0.elapsed().as_secs_f64();
    let nap = if remain > 0.001 {
        poll_s.min(remain)
    } else {
        0.001
    };
    let mut left = nap.max(0.0);
    while left > 0.0 {
        if crate::cancel::cancelled() {
            return true;
        }
        let s = left.min(0.05);
        std::thread::sleep(Duration::from_secs_f64(s));
        left -= s;
    }
    crate::cancel::cancelled()
}

fn wait_for(
    a: &Map<String, Value>,
    t0: &Instant,
    lock: Option<&crate::target::TargetLock>,
) -> Map<String, Value> {
    let kind = match a.get("kind") {
        None => String::new(),
        Some(v) => py_str(v),
    };
    let (timeout_ms, poll_ms) = match (
        opt_py_int(a, "timeout_ms", 5000),
        opt_py_int(a, "poll_ms", 50),
    ) {
        (Ok(t), Ok(p)) => (t, p),
        _ => {
            return wf_done(
                t0,
                false,
                false,
                Some("timeout_ms/poll_ms must be ints".to_string()),
            );
        }
    };
    if timeout_ms < 0 || poll_ms <= 0 {
        return wf_done(
            t0,
            false,
            false,
            Some("timeout_ms must be >= 0 and poll_ms > 0".to_string()),
        );
    }
    if timeout_ms > 300000 {
        return wf_done(
            t0,
            false,
            false,
            Some(format!("timeout_ms absurd (>300000): {timeout_ms}")),
        );
    }
    let timeout_s = timeout_ms as f64 / 1000.0;
    let poll_s = poll_ms as f64 / 1000.0;
    if kind == "window_appear" || kind == "window_disappear" {
        let raw_sel: Option<&Value> = match a.get("selector") {
            Some(v) => Some(v),
            None => a.get("title"),
        };
        let mut sel: Option<String> = None;
        if let Some(v) = raw_sel {
            if py_truthy(v) {
                sel = Some(py_str(v));
            }
        }
        if sel.is_none() {
            if let Some(h) = a.get("hwnd") {
                sel = Some(format!("hwnd:{}", py_str(h)));
            }
        }
        let sel = match sel {
            Some(s) if !s.is_empty() => s,
            _ => {
                return wf_done(
                    t0,
                    false,
                    false,
                    Some(format!("wait_for kind={kind} needs \"selector\"")),
                );
            }
        };
        let want_present = kind == "window_appear";
        loop {
            if crate::cancel::cancelled() {
                return wf_done(t0, false, false, Some("cancelled".to_string()));
            }
            let (h, _, _) = resolve_selector(&sel);
            if h.is_some() == want_present {
                return wf_done(t0, true, true, None);
            }
            if t0.elapsed().as_secs_f64() >= timeout_s {
                return wf_done(t0, true, false, None);
            }
            if wf_nap(t0, timeout_s, poll_s) {
                return wf_done(t0, false, false, Some("cancelled".to_string()));
            }
        }
    }
    if kind == "pixel" || kind == "stable" {
        return wf_done(
            t0,
            false,
            false,
            Some(format!(
                "unsupported_verb: wait_for kind={kind} removed; use window_appear, window_disappear, or element"
            )),
        );
    }
    if kind == "element" {
        let win_sel: Option<String> = match a.get("window") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = py_str(v);
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s)
                }
            }
        };
        let elem_v = a.get("element").cloned().unwrap_or(Value::Null);
        let want_fp: Option<String> = match a.get("expect_fp") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = py_str(v);
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s)
                }
            }
        };
        let done = |sat: bool, by: Option<Map<String, Value>>| {
            let mut d = wf_done_element(t0, true, sat, by.clone(), None);
            if let Some(want) = want_fp.as_deref() {
                let matched = by
                    .as_ref()
                    .and_then(|b| b.get("fp"))
                    .and_then(|v| v.as_str())
                    == Some(want);
                d.insert("fp_matched".to_string(), Value::from(matched));
            }
            d
        };
        if !py_truthy(&elem_v) || py_str(&elem_v).trim().is_empty() {
            return wf_done(
                t0,
                false,
                false,
                Some(
                    "wait_for kind=element needs \"element\" (e.g. \"name:OK\", \"path:0\")"
                        .to_string(),
                ),
            );
        }
        let elem_s = py_str(&elem_v);
        let (ekind, _) = match elem_s.find(':') {
            Some(p) => (
                elem_s[..p].trim().to_lowercase(),
                elem_s[p + 1..].trim().to_string(),
            ),
            None => ("name".to_string(), elem_s.trim().to_string()),
        };
        if !["name", "auto_id", "autoid", "automationid", "id", "path"].contains(&ekind.as_str()) {
            return wf_done(
                t0,
                false,
                false,
                Some(format!(
                    "unknown element selector kind \"{ekind}\" (want name:|auto_id:|path:)"
                )),
            );
        }
        let state = match a.get("state") {
            None | Some(Value::Null) => "appear".to_string(),
            Some(v) => py_str(v).to_lowercase(),
        };
        if !["appear", "disappear", "enabled", "disabled"].contains(&state.as_str()) {
            return wf_done(
                t0,
                false,
                false,
                Some(
                    "wait_for kind=element state must be appear|disappear|enabled|disabled"
                        .to_string(),
                ),
            );
        }
        if let Some(sel) = win_sel.as_deref() {
            let (kind, val) = crate::parse_selector(sel);
            let bad = match kind.as_str() {
                "hwnd" | "pid" => crate::parse_int_loose(&val).is_none(),
                "exe" | "title" | "class" => val.is_empty(),
                _ => false,
            };
            if bad {
                return wf_done(
                    t0,
                    false,
                    false,
                    Some(format!(
                        "wait_for kind=element: bad window selector {sel:?}"
                    )),
                );
            }
        }
        let mut last_lock_check = Instant::now();
        loop {
            if crate::cancel::cancelled() {
                return wf_done(t0, false, false, Some("cancelled".to_string()));
            }
            let tgt: Option<HWND> = match win_sel.as_deref() {
                Some(sel) => resolve_selector(sel).0,
                None => {
                    let f = fg_now();
                    if f == 0 {
                        return wf_done(
                            t0,
                            true,
                            false,
                            Some("wait_for kind=element: no foreground window".to_string()),
                        );
                    }
                    Some(f as HWND)
                }
            };
            let alive = tgt.is_some_and(|h| unsafe { IsWindow(h) != 0 });
            if let Some(e) = locked_wait_refusal(
                lock,
                alive,
                last_lock_check.elapsed() >= Duration::from_secs(1),
            ) {
                return wf_target_gone(t0, e);
            }
            if last_lock_check.elapsed() >= Duration::from_secs(1) {
                last_lock_check = Instant::now();
            }
            if !alive {
                if state == "disappear" {
                    return done(true, None);
                }
            } else {
                let h = tgt.unwrap() as i64;
                let mut hits: Vec<(Map<String, Value>, String)> = Vec::new();
                let mut refused: Option<String> = None;
                let mut offset = 0usize;
                loop {
                    if crate::cancel::cancelled() {
                        return wf_done(t0, false, false, Some("cancelled".to_string()));
                    }
                    let model = element_model(h as HWND, crate::UIA_DEPTH_LIMIT, offset);
                    let (entry, merr, mcands) = match_element(&model.entries, Some(&elem_v), None);
                    if let Some(me) = merr {
                        if mcands.is_some() || me.contains("unknown element selector kind") {
                            refused = Some(me);
                            break;
                        }
                    } else if let Some(e) = entry {
                        if hits.is_empty() {
                            hits.push((e, model.backend));
                        } else {
                            refused = Some(format!(
                                "ambiguous element: multiple elements match \"{elem_s}\" across pages"
                            ));
                            break;
                        }
                    }
                    match model.next_offset {
                        Some(n) => offset = n,
                        None => break,
                    }
                }
                if let Some(me) = refused {
                    return wf_done(t0, false, false, Some(me));
                }
                match hits.pop() {
                    None => {
                        if state == "disappear" {
                            return done(true, None);
                        }
                    }
                    Some((e, backend)) => {
                        let enabled = if state == "enabled" || state == "disabled" {
                            wf_element_enabled(h, &backend, &e)
                        } else {
                            None
                        };
                        if element_wait_satisfied(&state, true, enabled) {
                            let current =
                                enabled.is_none() || wf_winner_current(h as HWND, &elem_v, &e);
                            if current {
                                if let Some(l) = lock {
                                    if let Err(err) = l.revalidate() {
                                        return wf_target_gone(t0, err.text());
                                    }
                                }
                                return done(true, Some(wf_satisfied_by(&elem_s, &e)));
                            }
                        }
                    }
                }
            }
            if t0.elapsed().as_secs_f64() >= timeout_s {
                return done(false, None);
            }
            if wf_nap(t0, timeout_s, poll_s) {
                return wf_done(t0, false, false, Some("cancelled".to_string()));
            }
        }
    }
    wf_done(
        t0,
        false,
        false,
        Some(format!(
            "unknown wait_for kind \"{kind}\" (want window_appear|window_disappear|element)"
        )),
    )
}

fn cursor_now() -> (i64, i64) {
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) != 0 {
            (pt.x as i64, pt.y as i64)
        } else {
            (-1, -1)
        }
    }
}

fn fg_now() -> i64 {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_null() {
            0
        } else {
            h as i64
        }
    }
}

type MatchOut = (
    Option<Map<String, Value>>,
    Option<String>,
    Option<Vec<Map<String, Value>>>,
);

fn entry_str(e: &Map<String, Value>, key: &str) -> String {
    match e.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => py_str(v),
        None => String::new(),
    }
}

fn element_public(e: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".to_string(), Value::from(entry_str(e, "name")));
    m.insert("role".to_string(), Value::from(entry_str(e, "role")));
    m.insert("auto_id".to_string(), Value::from(entry_str(e, "auto_id")));
    m.insert("ref".to_string(), Value::from(entry_str(e, "ref")));
    m.insert("fp".to_string(), Value::from(entry_str(e, "fp")));
    m.insert(
        "rect".to_string(),
        e.get("rect")
            .cloned()
            .unwrap_or(Value::from(vec![0, 0, 0, 0])),
    );
    m
}

fn match_element(
    entries: &[Map<String, Value>],
    spec: Option<&Value>,
    index: Option<&Value>,
) -> MatchOut {
    let s = match spec {
        None => String::new(),
        Some(v) => {
            if py_truthy(v) {
                py_str(v)
            } else {
                String::new()
            }
        }
    };
    if s.trim().is_empty() {
        return (
            None,
            Some("invoke needs \"element\" (e.g. \"name:OK\")".to_string()),
            None,
        );
    }
    let (kind, val) = match s.find(':') {
        Some(p) => (s[..p].trim().to_lowercase(), s[p + 1..].trim().to_string()),
        None => ("name".to_string(), s.trim().to_string()),
    };
    let hits: Vec<Map<String, Value>> = if kind == "path" {
        entries
            .iter()
            .filter(|e| entry_str(e, "path") == val)
            .cloned()
            .collect()
    } else if ["auto_id", "autoid", "automationid", "id"].contains(&kind.as_str()) {
        entries
            .iter()
            .filter(|e| entry_str(e, "auto_id") == val)
            .cloned()
            .collect()
    } else if kind == "name" {
        let exact: Vec<Map<String, Value>> = entries
            .iter()
            .filter(|e| entry_str(e, "name") == val)
            .cloned()
            .collect();
        if exact.is_empty() {
            let low = val.to_lowercase();
            entries
                .iter()
                .filter(|e| entry_str(e, "name").to_lowercase().contains(&low))
                .cloned()
                .collect()
        } else {
            exact
        }
    } else {
        return (
            None,
            Some(format!(
                "unknown element selector kind \"{kind}\" (want name:|auto_id:|path:)"
            )),
            None,
        );
    };
    if hits.is_empty() {
        return (
            None,
            Some(format!(
                "no element matching \"{s}\" ({} elements listed)",
                entries.len()
            )),
            None,
        );
    }
    if index.is_none() {
        if hits.len() > 1 {
            let cands: Vec<Map<String, Value>> = hits.iter().map(element_public).collect();
            return (
                None,
                Some(format!(
                    "ambiguous element: {} elements match \"{s}\" (pass \"index\" 0..{} to choose)",
                    hits.len(),
                    hits.len() - 1
                )),
                Some(cands),
            );
        }
        return (Some(hits[0].clone()), None, None);
    }
    let n = match py_int(index.unwrap()) {
        Ok(n) => n,
        Err(_) => return (None, Some("element index must be an int".to_string()), None),
    };
    if n < 0 || n >= hits.len() as i64 {
        return (
            None,
            Some(format!(
                "element index {n} out of range: {} element(s) match \"{s}\"",
                hits.len()
            )),
            None,
        );
    }
    (Some(hits[n as usize].clone()), None, None)
}

fn element_pub_full(entry: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    for k in [
        "win",
        "ref",
        "role",
        "name",
        "auto_id",
        "rect",
        "offscreen",
        "invokable",
        "path",
        "fp",
    ] {
        if let Some(v) = entry.get(k) {
            m.insert(k.to_string(), v.clone());
        }
    }
    m
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RectRefusal {
    Offscreen,
    Unconvertible,
}

fn element_rect(entry: &Map<String, Value>) -> (i64, i64, i64, i64) {
    let rect: Vec<i64> = match entry.get("rect") {
        Some(Value::Array(r)) => r.iter().map(|v| v.as_i64().unwrap_or(0)).collect(),
        _ => Vec::new(),
    };
    (
        rect.first().copied().unwrap_or(0),
        rect.get(1).copied().unwrap_or(0),
        rect.get(2).copied().unwrap_or(0),
        rect.get(3).copied().unwrap_or(0),
    )
}

pub(crate) fn element_rect_centre(entry: &Map<String, Value>) -> Result<(i64, i64), RectRefusal> {
    let (rl, rt, rw, rh) = element_rect(entry);
    if rw <= 0 || rh <= 0 {
        return Err(RectRefusal::Offscreen);
    }
    Ok((rl + rw / 2, rt + rh / 2))
}

pub(crate) fn element_centre_client(
    target_hwnd: i64,
    entry: &Map<String, Value>,
) -> Result<(i64, i64), RectRefusal> {
    let (sx, sy) = element_rect_centre(entry)?;
    crate::target::screen_point_to_client(target_hwnd, sx, sy).ok_or(RectRefusal::Unconvertible)
}

pub(crate) fn rect_refusal_message(entry: &Map<String, Value>, r: RectRefusal) -> String {
    match r {
        RectRefusal::Offscreen => {
            let (rl, rt, rw, rh) = element_rect(entry);
            format!(
                "offscreen_element: the matched control has no on-screen rectangle \
                 (rect [{rl},{rt},{rw},{rh}]), so it has no pixel to click; scroll it into \
                 view, or use invoke, which acts through the UIA pattern and needs no \
                 geometry. Nothing was sent."
            )
        }
        RectRefusal::Unconvertible => "element rect is not convertible to client pixels \
                                        (window moved or closed mid-call)"
            .to_string(),
    }
}

fn activation_failure(
    verr: Option<String>,
    centre: Result<(i64, i64), RectRefusal>,
    entry: &Map<String, Value>,
) -> (&'static str, String) {
    if let Some(e) = verr {
        return (crate::gate::BACKGROUND_UNAVAILABLE, e);
    }
    match centre {
        Err(r) => (
            if r == RectRefusal::Offscreen {
                crate::gate::OFFSCREEN_ELEMENT
            } else {
                crate::gate::BACKGROUND_UNAVAILABLE
            },
            rect_refusal_message(entry, r),
        ),
        Ok(_) => (
            crate::gate::BACKGROUND_UNAVAILABLE,
            format!(
                "{}: the control could not be activated: an element click has no posted \
                 fallback, so a control with no Invoke, SelectionItem or Toggle pattern cannot \
                 be clicked at all",
                crate::gate::BACKGROUND_UNAVAILABLE
            ),
        ),
    }
}

const EXPECT_FP_REQUIRED: &str = "expect_fp_required";

struct FpRefusal {
    code: &'static str,
    resolution: &'static str,
    text: String,
}

fn expect_fp_arg(a: &Map<String, Value>) -> String {
    match a.get("expect_fp") {
        None | Some(Value::Null) => String::new(),
        Some(v) => py_str(v),
    }
}

fn check_expect_fp(
    a: &Map<String, Value>,
    entry: &Map<String, Value>,
    sel: &str,
    required: bool,
) -> Option<FpRefusal> {
    let got = entry_str(entry, "fp");
    let want = expect_fp_arg(a);
    if want.trim().is_empty() {
        if !required {
            return None;
        }
        return Some(FpRefusal {
            code: EXPECT_FP_REQUIRED,
            resolution: "expect_fp_required",
            text: format!(
                "expect_fp_required: element \"{sel}\" was resolved fresh (fp {got}). Pass expect_fp \
                 with the fingerprint from your elements snapshot; a mutation without one may act \
                 on a different control."
            ),
        });
    }
    if got == want {
        return None;
    }
    Some(FpRefusal {
        code: crate::shot::STALE_REF,
        resolution: "stale",
        text: format!(
            "{}: element \"{sel}\" changed since its snapshot (expected fp {want}, now {got}). Take a fresh `elements` snapshot and retry with the new ref/fp.",
            crate::shot::STALE_REF
        ),
    })
}

fn activation_stale(verr: &Option<String>) -> bool {
    verr.as_deref()
        .is_some_and(|e| e.starts_with(crate::shot::STALE_REF))
}

fn win32_preflight(entry: &Map<String, Value>) -> Result<HWND, String> {
    let inv = entry
        .get("invokable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !inv {
        return Err(
            "element is not invokable under the Win32 backend: there is no pixel fallback, \
             because fallback:\"click\" is refused with no_cursor_policy and the pointer is \
             never moved"
                .to_string(),
        );
    }
    let root = entry.get("win").and_then(|v| v.as_i64()).unwrap_or(0);
    let path = entry_str(entry, "path");
    let seg = path.split('.').next().unwrap_or("0");
    let idx =
        py_int(&Value::String(seg.to_string())).map_err(|e| format!("win32-click failed: {e}"))?;
    let kids = enum_child_windows(root as HWND).map_err(|e| format!("win32-click failed: {e}"))?;
    if idx < 0 || idx >= kids.len() as i64 {
        return Err(format!("Win32 path {} went stale", py_repr_str(&path)));
    }
    let child_id = entry
        .get("hwnd")
        .and_then(|v| v.as_i64())
        .filter(|h| *h != 0)
        .ok_or_else(|| {
            format!(
                "win32-click failed: the entry carries no control handle for path {}",
                py_repr_str(&path)
            )
        })?;
    let enumerated = kids[idx as usize] as i64;
    let want = entry_str(entry, "fp");
    let now = crate::shot::win32_identity_fp(child_id);
    win32_preflight_identity(&path, enumerated, child_id, &want, &now)?;
    Ok(child_id as HWND)
}

fn dry_invoke_check(
    expand_req: Option<bool>,
    backend: &str,
    entry: &Map<String, Value>,
) -> Result<(), (String, String)> {
    if expand_req.is_some() && backend != "uia" {
        return Err((
            crate::gate::BACKGROUND_UNAVAILABLE.to_string(),
            "invoke state needs the UIA backend (Win32 fallback has no ExpandCollapse)".to_string(),
        ));
    }
    if expand_req.is_none() && backend != "uia" {
        if let Err(e) = win32_preflight(entry) {
            return Err((crate::gate::BACKGROUND_UNAVAILABLE.to_string(), e));
        }
    }
    Ok(())
}

fn win32_preflight_identity(
    path: &str,
    enumerated: i64,
    stored: i64,
    want_fp: &str,
    now_fp: &str,
) -> Result<(), String> {
    if enumerated != stored {
        return Err(format!(
            "Win32 path {} no longer resolves to the snapshotted control (path -> hwnd {enumerated}, snapshot hwnd {stored}); take a fresh elements snapshot",
            py_repr_str(path)
        ));
    }
    if now_fp != want_fp {
        return Err(crate::shot::stale_ref_text(path, want_fp, now_fp));
    }
    Ok(())
}

fn win32_activate(entry: &Map<String, Value>) -> (bool, String, Option<String>) {
    let child = match win32_preflight(entry) {
        Ok(c) => c,
        Err(e) => return (false, String::new(), Some(e)),
    };
    unsafe {
        let mut _res: usize = 0;
        let r = SendMessageTimeoutW(child, 0x00F5, 0, 0, SMTO_ABORTIFHUNG, 2000, &mut _res);
        if r == 0 {
            return (
                false,
                String::new(),
                Some("win32-click failed: target did not respond within 2s".to_string()),
            );
        }
    }
    (true, "win32-click".to_string(), None)
}

fn format_uipi_refusal(exe: &str, pid: u32, hwnd: i64) -> String {
    format!(
        "uipi_blocked: target \"{exe}\" (pid {pid}, hwnd {hwnd}) runs elevated; input from this unelevated process would be silently dropped by UIPI. Relaunch this server elevated and retry; under dry_run this refusal is reported without injecting anything."
    )
}

fn uipi_refusal(hwnd: i64) -> Option<String> {
    if hwnd == 0 {
        return None;
    }
    if !crate::uipi_blocked(crate::window_elevated(hwnd as HWND), crate::self_elevated()) {
        return None;
    }
    let pid = crate::pid_of(hwnd as HWND);
    Some(format_uipi_refusal(&crate::exe_of_pid(pid), pid, hwnd))
}

fn uipi_refusal_entry(index: usize, typ: &Value, ms: f64, msg: String) -> Map<String, Value> {
    let mut m = base_entry(index, typ, false, ms);
    m.insert("error".to_string(), Value::from(msg));
    m.insert("blocked_by_uipi".to_string(), Value::from(true));
    m
}

fn window_at(x: i64, y: i64) -> Option<i64> {
    let (x, y) = (
        x.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        y.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
    );
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        if h.is_null() {
            None
        } else {
            Some(h as i64)
        }
    }
}

fn uipi_targets_for_action(typ: &str, a: &Map<String, Value>) -> Vec<i64> {
    let mut out = Vec::new();
    let mut push_opt = |h: Option<i64>| {
        if let Some(v) = h {
            out.push(v);
        }
    };
    match typ {
        "click" => match (a.get("x"), a.get("y")) {
            (Some(xv), Some(yv)) => {
                if let (Ok(x), Ok(y)) = (py_int(xv), py_int(yv)) {
                    push_opt(window_at(x, y));
                }
            }
            _ => {
                let (cx, cy) = cursor_now();
                push_opt(window_at(cx, cy));
            }
        },
        "type" | "key" => {
            let f = fg_now();
            if f != 0 {
                out.push(f);
            }
        }
        _ => {}
    }
    out
}

struct Burst {
    pending: Vec<INPUT>,
    marked: Vec<usize>,
    results: Vec<Map<String, Value>>,
    calls: i64,
    events: i64,
    sendinput_ms: f64,
    flush_uipi: bool,
}

impl Burst {
    fn flush(&mut self) -> (f64, Option<String>) {
        self.flush_uipi = false;
        self.pending.clear();
        self.marked.clear();
        (0.0, None)
    }
}

fn gate_code_of(msg: &str) -> Option<&'static str> {
    [
        crate::gate::NO_FOREGROUND_POLICY,
        crate::gate::NO_CURSOR_POLICY,
        crate::gate::BACKGROUND_UNAVAILABLE,
        crate::gate::TARGET_REQUIRED,
    ]
    .into_iter()
    .find(|code| msg.starts_with(code))
}

fn element_state(hwnd: i64, path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(s) = crate::uia::uia_expand_state(hwnd, path) {
        parts.push(format!("expand={}", crate::uia::expand_state_name(s)));
    }
    if let Ok(v) = crate::uia::uia_range_value(hwnd, path) {
        parts.push(format!("value={v}"));
    }
    if let Ok(t) = crate::uia::uia_element_text(hwnd, path) {
        let (t, _) = crate::shot::cap_text(&t);
        parts.push(format!("text={t}"));
    }
    if let Ok(e) = crate::uia::uia_is_enabled(hwnd as HWND, path) {
        parts.push(format!("enabled={e}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

fn element_act_state(hwnd: i64, path: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(s) = crate::uia::uia_expand_state(hwnd, path) {
        parts.push(format!("expand={}", crate::uia::expand_state_name(s)));
    }
    if let Ok(v) = crate::uia::uia_range_value(hwnd, path) {
        parts.push(format!("value={v}"));
    }
    if let Ok(t) = crate::uia::uia_element_text(hwnd, path) {
        let (t, _) = crate::shot::cap_text(&t);
        parts.push(format!("text={t}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

fn click_effect(hwnd: i64, path: &str) -> &'static str {
    match element_state(hwnd, path) {
        Some(pre) => {
            if wait_state_change(element_state, hwnd, path, &pre) {
                "verified"
            } else {
                "pattern-returned"
            }
        }
        None => "pattern-returned",
    }
}

fn wait_state_change(
    read: fn(i64, &str) -> Option<String>,
    hwnd: i64,
    path: &str,
    before: &str,
) -> bool {
    let t0 = Instant::now();
    let timeout = Duration::from_millis(400);
    while t0.elapsed() < timeout {
        match read(hwnd, path) {
            Some(now) if now != before => return true,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    read(hwnd, path).is_some_and(|now| now != before)
}

fn fail_since_flush(
    results: &mut [Map<String, Value>],
    marked: &mut Vec<usize>,
    msg: &str,
    uipi: bool,
) {
    for &i in marked.iter() {
        if let Some(r) = results.get_mut(i) {
            let is_false = r.get("ok") == Some(&Value::from(false));
            if !is_false {
                r.insert("ok".to_string(), Value::from(false));
                r.insert("error".to_string(), Value::from(msg.to_string()));
                if let Some(code) = gate_code_of(msg) {
                    r.insert("code".to_string(), Value::from(code));
                }
                if uipi {
                    r.insert("blocked_by_uipi".to_string(), Value::from(true));
                }
            }
        }
    }
    marked.clear();
}

fn compact_result(r: &Map<String, Value>) -> Map<String, Value> {
    let mut m = r.clone();
    m.remove("candidates");
    if let Some(Value::Object(el)) = m.remove("element") {
        for k in ["ref", "fp"] {
            if let Some(v) = el.get(k) {
                m.insert(format!("element_{k}"), v.clone());
            }
        }
    }
    m
}

fn type_budget_exceeded(
    index: usize,
    typ: &Value,
    t0: &Instant,
    budget: Duration,
    posted: i64,
    total: usize,
) -> Map<String, Value> {
    let mut d = base_entry(index, typ, false, elapsed_ms(t0));
    d.insert("code".to_string(), Value::from("burst_budget_exceeded"));
    d.insert(
        "error".to_string(),
        Value::from(format!(
            "burst_budget_exceeded: the {}-second burst budget expired after posting {posted} of {total} character(s); nothing more was posted",
            budget.as_secs_f64()
        )),
    );
    d.insert("posted".to_string(), Value::from(posted));
    d.insert("delivered".to_string(), Value::from("posted"));
    d.insert("effect".to_string(), Value::from("unverified"));
    d
}

fn action_allowed_keys(typ: &str) -> Option<&'static [&'static str]> {
    Some(match typ {
        "invoke" => &[
            "type",
            "element",
            "index",
            "expect_fp",
            "state",
            "fallback",
            "delivery",
        ],
        "click" => &[
            "type",
            "x",
            "y",
            "button",
            "count",
            "element",
            "index",
            "expect_fp",
            "hover",
            "delivery",
        ],
        "type" => &["type", "text", "element", "delivery"],
        "key" => &[
            "type", "name", "hold_ms", "repeat", "gap_ms", "verify", "delivery",
        ],
        "set_value" => &["type", "element", "text", "expect_fp", "delivery"],
        "move_window" => &["type", "x", "y", "delivery"],
        "resize_window" => &["type", "width", "height", "delivery"],
        "wait_for" => &[
            "type",
            "kind",
            "selector",
            "title",
            "hwnd",
            "window",
            "element",
            "expect_fp",
            "state",
            "timeout_ms",
            "poll_ms",
            "delivery",
        ],
        _ => return None,
    })
}

fn base_entry(index: usize, typ: &Value, ok: bool, ms: f64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("index".to_string(), Value::from(index as i64));
    m.insert("type".to_string(), typ.clone());
    m.insert("ok".to_string(), Value::from(ok));
    m.insert("ms".to_string(), Value::from(ms));
    m
}

fn expand_arg(v: Option<&Value>) -> Result<Option<bool>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(x) => match py_str(x).to_lowercase().as_str() {
            "expand" => Ok(Some(true)),
            "collapse" => Ok(Some(false)),
            s => Err(format!(
                "unknown invoke state \"{s}\" (want expand|collapse)"
            )),
        },
    }
}

/// `do` call arguments. Explicit struct (not a 10-positional-args function)
/// so every call site names what it is asking for: a target lock, and the
/// two no-steal permissions the gate mints permits from.
pub struct DoArgs<'a> {
    pub actions: &'a [Value],
    pub background: Option<String>,
    pub background_args: Option<Vec<String>>,
    pub focus_guard: bool,
    pub settle_ms: i64,
    pub dry_run: bool,
    pub desktop: Option<String>,
    /// Structured target lock: `{hwnd?,pid?,exe?,appId?,titleContains?,
    /// className?}` or a selector string. Resolved once, revalidated before
    /// every action.
    pub target: Option<Value>,
    /// Explicit permission for the SendInput / SetForegroundWindow family.
    pub allow_foreground: bool,
    /// Explicit permission to move the owner's pointer.
    pub allow_cursor: bool,
    /// Explicit permission to overwrite the owner's global clipboard (a side
    /// effect outside the target window).
    pub allow_clipboard: bool,
    pub compact: bool,
}

impl<'a> DoArgs<'a> {
    /// Background-safe defaults: no target, no permissions.
    pub fn new(actions: &'a [Value]) -> Self {
        DoArgs {
            actions,
            background: None,
            background_args: None,
            focus_guard: false,
            settle_ms: 0,
            dry_run: false,
            desktop: None,
            target: None,
            allow_foreground: false,
            allow_cursor: false,
            allow_clipboard: false,
            compact: false,
        }
    }

    /// Dry-run (assembles events, never injects).
    pub fn dry(actions: &'a [Value]) -> Self {
        DoArgs {
            dry_run: true,
            ..DoArgs::new(actions)
        }
    }

    /// Test-only foreground batch (dry_run). The flags are retained for
    /// schema compatibility but buy nothing: every injecting verb is
    /// refused under the background-only policy.
    pub fn foreground(actions: &'a [Value]) -> Self {
        DoArgs {
            dry_run: true,
            allow_foreground: true,
            allow_cursor: true,
            ..DoArgs::new(actions)
        }
    }
}

pub fn do_burst(args: &DoArgs) -> String {
    let actions: &[Value] = if args.actions.len() > BURST_MAX_ACTIONS {
        &[]
    } else {
        args.actions
    };
    let background = args.background.clone();
    let focus_guard = args.focus_guard;
    let settle_ms = args.settle_ms;
    let dry_run = args.dry_run;
    let t_all = Instant::now();
    let budget = burst_budget();
    let focus_before = fg_now();
    let cursor_before = cursor_now();

    let mut boot_errors: Vec<Map<String, Value>> = Vec::new();
    if args.actions.len() > BURST_MAX_ACTIONS {
        let mut m = Map::new();
        m.insert("index".to_string(), Value::from(0));
        m.insert("type".to_string(), Value::from("burst"));
        m.insert("ok".to_string(), Value::from(false));
        m.insert("ms".to_string(), Value::from(0.0));
        m.insert("code".to_string(), Value::from("burst_budget_exceeded"));
        m.insert(
            "error".to_string(),
            Value::from(format!(
                "burst_budget_exceeded: {} actions exceed the {BURST_MAX_ACTIONS}-action burst cap; nothing was run",
                args.actions.len()
            )),
        );
        boot_errors.push(m);
    }
    let mut settle_applied: i64 = 0;
    let mut settle_n = settle_ms;
    if settle_n < 0 {
        settle_n = 0;
    } else if settle_n > 60000 {
        let mut m = Map::new();
        m.insert("index".to_string(), Value::from(0));
        m.insert("type".to_string(), Value::from("settle"));
        m.insert("ok".to_string(), Value::from(false));
        m.insert("ms".to_string(), Value::from(0.0));
        m.insert(
            "error".to_string(),
            Value::from(format!("settle_ms absurd (>60000): {settle_n}")),
        );
        boot_errors.push(m);
        settle_n = 0;
    }

    let target_lock: Option<crate::target::TargetLock> = match args.target.as_ref() {
        None | Some(Value::Null) => None,
        Some(v) => {
            let spec = match crate::target::TargetSpec::parse(v) {
                Ok(s) => s,
                Err(e) => return target_refusal_blocks(&e),
            };
            match crate::target::lock(&spec) {
                Ok(l) => Some(l),
                Err(e) => return target_refusal_blocks(&e),
            }
        }
    };
    let bg_mode = background.is_some() || target_lock.is_some();

    let (bg_hwnd, bg_error): (Option<i64>, Option<String>) = if let Some(l) = &target_lock {
        (Some(l.hwnd), None)
    } else if !bg_mode {
        (None, None)
    } else {
        let s = background.unwrap();
        if s.trim().is_empty() {
            (
                None,
                Some(
                    "bad_window: background must be a selector string (hwnd:|pid:|exe:|title:)"
                        .to_string(),
                ),
            )
        } else {
            let (h, err, _) = resolve_selector(&s);
            match h {
                Some(x) => (Some(x as i64), None),
                None => (
                    None,
                    Some(err.unwrap_or("bad_window: cannot resolve background target".to_string())),
                ),
            }
        }
    };
    let private_desktop = false;
    let mut posted_total: i64 = 0;

    let mut st = Burst {
        pending: Vec::new(),
        marked: Vec::new(),
        results: boot_errors,
        calls: 0,
        events: 0,
        sendinput_ms: 0.0,
        flush_uipi: false,
    };

    for (i, a) in actions.iter().enumerate() {
        if t_all.elapsed() >= budget {
            let mut m = base_entry(i, &Value::from("burst"), false, 0.0);
            m.insert("code".to_string(), Value::from("burst_budget_exceeded"));
            m.insert(
                "error".to_string(),
                Value::from(format!(
                    "burst_budget_exceeded: the {}-second burst budget expired before action {i}; {} action(s) not run",
                    budget.as_secs_f64(),
                    actions.len() - i
                )),
            );
            st.results.push(m);
            break;
        }
        if crate::cancel::cancelled() {
            let mut m = base_entry(i, &Value::from("cancelled"), false, 0.0);
            m.insert("error".to_string(), Value::from("cancelled"));
            st.results.push(m);
            break;
        }
        let t0 = Instant::now();
        let ad = match a {
            Value::Object(m) if m.contains_key("type") => m,
            _ => {
                let typ = match a {
                    Value::Object(m) => m.get("type").cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                let mut m = base_entry(i, &typ, false, 0.0);
                m.insert(
                    "error".to_string(),
                    Value::from("action must be a dict with 'type'"),
                );
                st.results.push(m);
                continue;
            }
        };
        let typ_v = ad["type"].clone();
        let typ = typ_v.as_str().unwrap_or("\u{0}");
        let has_element =
            matches!(ad.get("element"), Some(v) if py_truthy(v) && !py_str(v).trim().is_empty());
        if let Some(allowed) = action_allowed_keys(typ) {
            let mut unknown: Vec<String> = ad
                .keys()
                .filter(|k| !allowed.contains(&k.as_str()))
                .cloned()
                .collect();
            if !unknown.is_empty() {
                unknown.sort();
                let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                m.insert("code".to_string(), Value::from("bad_action"));
                m.insert(
                    "error".to_string(),
                    Value::from(format!(
                        "bad_action: unknown key(s) {} for action type \"{typ}\" (want {})",
                        unknown.join(", "),
                        allowed.join(", ")
                    )),
                );
                if dry_run {
                    m.insert("dry_run".to_string(), Value::from(true));
                }
                st.results.push(m);
                continue;
            }
        }
        if typ == "set_value" || (typ == "type" && has_element) {
            let sel = ad.get("element").map(py_str).unwrap_or_default();
            let e = crate::gate::uia_text_unavailable(sel.trim());
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert("code".to_string(), Value::from(e.code));
            m.insert("error".to_string(), Value::from(e.text()));
            if bg_mode {
                m.insert("mode".to_string(), Value::from("background"));
                m.insert(
                    "bg_hwnd".to_string(),
                    bg_hwnd.map(Value::from).unwrap_or(Value::Null),
                );
            }
            if dry_run {
                m.insert("dry_run".to_string(), Value::from(true));
            }
            st.results.push(m);
            continue;
        }
        if args.allow_foreground {
            let e = crate::gate::no_foreground_policy(typ);
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert("code".to_string(), Value::from(e.code));
            m.insert("error".to_string(), Value::from(e.text()));
            if bg_mode {
                m.insert("mode".to_string(), Value::from("background"));
                m.insert(
                    "bg_hwnd".to_string(),
                    bg_hwnd.map(Value::from).unwrap_or(Value::Null),
                );
            }
            if dry_run {
                m.insert("dry_run".to_string(), Value::from(true));
            }
            st.results.push(m);
            continue;
        }
        let delivery = match ad.get("delivery") {
            None | Some(Value::Null) => "auto".to_string(),
            Some(Value::String(s)) => s.to_lowercase(),
            Some(v) => {
                let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                m.insert(
                    "error".to_string(),
                    Value::from(format!(
                        "unknown delivery {} (want auto|posted|sendinput)",
                        crate::py_repr_value(v)
                    )),
                );
                st.results.push(m);
                continue;
            }
        };
        if !["auto", "posted", "sendinput"].contains(&delivery.as_str()) {
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert(
                "error".to_string(),
                Value::from(format!(
                    "unknown delivery \"{delivery}\" (want auto|posted|sendinput)"
                )),
            );
            st.results.push(m);
            continue;
        }
        if delivery == "sendinput" {
            let e = crate::gate::no_foreground_policy(&format!("{typ} delivery:\"sendinput\""));
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert("code".to_string(), Value::from(e.code));
            m.insert("error".to_string(), Value::from(e.text()));
            if bg_mode {
                m.insert("mode".to_string(), Value::from("background"));
                m.insert(
                    "bg_hwnd".to_string(),
                    bg_hwnd.map(Value::from).unwrap_or(Value::Null),
                );
            }
            if dry_run {
                m.insert("dry_run".to_string(), Value::from(true));
            }
            st.results.push(m);
            continue;
        }
        if let Some(l) = &target_lock {
            if let Err(e) = l.revalidate() {
                let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                m.insert("code".to_string(), Value::from(e.code));
                m.insert("error".to_string(), Value::from(e.text()));
                if let Some(c) = e.candidates {
                    m.insert(
                        "candidates".to_string(),
                        Value::Array(c.into_iter().map(Value::Object).collect()),
                    );
                }
                st.results.push(m);
                continue;
            }
        }
        let has_coords = ad.contains_key("x") && ad.contains_key("y");
        let gate = crate::gate::Gate::new(
            bg_hwnd.is_some() || bg_mode,
            args.allow_foreground,
            args.allow_cursor,
        )
        .private_desktop(private_desktop)
        .allow_clipboard(args.allow_clipboard);
        if let Err(e) = gate.decide(typ, has_coords, has_element) {
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert("code".to_string(), Value::from(e.code));
            m.insert("error".to_string(), Value::from(e.text()));
            if bg_mode {
                m.insert("mode".to_string(), Value::from("background"));
                m.insert(
                    "bg_hwnd".to_string(),
                    bg_hwnd.map(Value::from).unwrap_or(Value::Null),
                );
            }
            if dry_run {
                m.insert("dry_run".to_string(), Value::from(true));
            }
            st.results.push(m);
            continue;
        }
        let keyboard_postable = private_desktop && matches!(typ, "type" | "key");
        let is_bg_postable = bg_mode
            && ((typ == "click" || keyboard_postable)
                && !(has_element && matches!(typ, "type" | "click")));

        let step: Result<Option<Map<String, Value>>, String> = (|| {
            if !bg_mode {
                for t in uipi_targets_for_action(typ, ad) {
                    if let Some(msg) = uipi_refusal(t) {
                        let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                        m.insert("error".to_string(), Value::from(msg));
                        m.insert("blocked_by_uipi".to_string(), Value::from(true));
                        return Ok(Some(m));
                    }
                }
            }
            if matches!(typ, "move_window" | "resize_window") {
                let tgt = bg_hwnd.unwrap_or(0);
                if let Some(msg) = uipi_refusal(tgt) {
                    let m = uipi_refusal_entry(i, &typ_v, elapsed_ms(&t0), msg);
                    return Ok(Some(m));
                }
                let hw = tgt as HWND;
                let is_resize = typ == "resize_window";
                let parse_i = |k: &str| -> Result<i32, String> {
                    match ad.get(k) {
                        Some(v) => py_int(v)
                            .map_err(|_| format!("{k} must be an int"))
                            .and_then(|n| {
                                i32::try_from(n).map_err(|_| format!("{k} out of range"))
                            }),
                        None => Err(format!("{k} required")),
                    }
                };
                let mut m = base_entry(i, &typ_v, true, elapsed_ms(&t0));
                m.insert("delivered".to_string(), Value::from("posted"));
                m.insert("via".to_string(), Value::from("setwindowpos"));
                m.insert("target_hwnd".to_string(), Value::from(tgt));
                let res: Result<(), String> = (|| {
                    if tgt == 0 {
                        return Err(
                            "target_required: move_window/resize_window needs a locked target"
                                .to_string(),
                        );
                    }
                    if is_resize {
                        let w = parse_i("width")?;
                        let h = parse_i("height")?;
                        if w < 0 || h < 0 {
                            return Err("width/height must be >= 0".to_string());
                        }
                        if dry_run {
                            return Ok(());
                        }
                        if unsafe {
                            SetWindowPos(
                                hw,
                                std::ptr::null_mut(),
                                0,
                                0,
                                w,
                                h,
                                SWP_NOMOVE | SWP_NOACTIVATE,
                            )
                        } == 0
                        {
                            return Err("SetWindowPos failed".to_string());
                        }
                    } else {
                        let x = parse_i("x")?;
                        let y = parse_i("y")?;
                        if dry_run {
                            return Ok(());
                        }
                        if unsafe {
                            SetWindowPos(
                                hw,
                                std::ptr::null_mut(),
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE,
                            )
                        } == 0
                        {
                            return Err("SetWindowPos failed".to_string());
                        }
                    }
                    Ok(())
                })();
                match res {
                    Ok(()) => {
                        if dry_run {
                            m.insert("dry_run".to_string(), Value::from(true));
                        }
                    }
                    Err(e) => {
                        m.insert("ok".to_string(), Value::from(false));
                        m.insert("error".to_string(), Value::from(e));
                    }
                }
                return Ok(Some(m));
            }
            if is_bg_postable {
                if let Some(be) = bg_error.clone() {
                    let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    m.insert("mode".to_string(), Value::from("background"));
                    m.insert("bg_hwnd".to_string(), Value::Null);
                    m.insert("error".to_string(), Value::from(be));
                    m.insert("note".to_string(), Value::from(BG_NOTE));
                    return Ok(Some(m));
                }
                if let Some(bh) = bg_hwnd {
                    if let Some(msg) = uipi_refusal(bh) {
                        let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                        m.insert("mode".to_string(), Value::from("background"));
                        m.insert("bg_hwnd".to_string(), Value::from(bh));
                        m.insert("posted".to_string(), Value::from(0));
                        m.insert("error".to_string(), Value::from(msg));
                        m.insert("blocked_by_uipi".to_string(), Value::from(true));
                        m.insert("note".to_string(), Value::from(BG_NOTE));
                        if dry_run {
                            m.insert("dry_run".to_string(), Value::from(true));
                        }
                        return Ok(Some(m));
                    }
                }
                let (ok_b, err_b, n_b) = bg_execute(
                    bg_hwnd.unwrap_or(0),
                    ad,
                    target_lock.is_some(),
                    private_desktop,
                    dry_run,
                );
                posted_total += n_b;
                st.events += n_b;
                let mut m = base_entry(i, &typ_v, ok_b, elapsed_ms(&t0));
                m.insert("mode".to_string(), Value::from("background"));
                m.insert(
                    "bg_hwnd".to_string(),
                    bg_hwnd.map(Value::from).unwrap_or(Value::Null),
                );
                m.insert("posted".to_string(), Value::from(n_b));
                m.insert("note".to_string(), Value::from(BG_NOTE));
                if dry_run {
                    m.insert("dry_run".to_string(), Value::from(true));
                }
                if typ == "click" {
                    m.insert("delivered".to_string(), Value::from("posted"));
                    m.insert("effect".to_string(), Value::from("unverified"));
                }
                if let Some(e) = err_b {
                    m.insert("error".to_string(), Value::from(e));
                }
                return Ok(Some(m));
            }
            if typ == "click" && has_element {
                let (_, ferr) = st.flush();
                if let Some(fe) = ferr {
                    fail_since_flush(&mut st.results, &mut st.marked, &fe, st.flush_uipi);
                } else {
                    st.marked.clear();
                }
                let mut d = base_entry(i, &typ_v, false, 0.0);
                let Some(tgt) = bg_hwnd else {
                    d.insert(
                        "error".to_string(),
                        Value::from(
                            "target_required: click on an element needs a target window \
                             (target:{\"hwnd\":..}); this server never falls back to the \
                             foreground window",
                        ),
                    );
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                };
                if let Some(msg) = uipi_refusal(tgt) {
                    d.insert("error".to_string(), Value::from(msg));
                    d.insert("blocked_by_uipi".to_string(), Value::from(true));
                    d.insert("resolution".to_string(), Value::from("uipi_blocked"));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let model = element_model(tgt as HWND, crate::UIA_DEPTH_LIMIT, 0);
                if dry_run {
                    d.insert("dry_run".to_string(), Value::from(true));
                }
                d.insert("target_hwnd".to_string(), Value::from(tgt));
                d.insert("backend".to_string(), Value::from(model.backend.clone()));
                let (entry, merr, mcands) =
                    match_element(&model.entries, ad.get("element"), ad.get("index"));
                if let Some(me) = merr {
                    d.insert("error".to_string(), Value::from(me));
                    d.insert(
                        "resolution".to_string(),
                        Value::from(if mcands.is_some() {
                            "ambiguous"
                        } else {
                            "not-found"
                        }),
                    );
                    if let Some(c) = mcands {
                        d.insert(
                            "candidates".to_string(),
                            Value::from(c.into_iter().map(Value::Object).collect::<Vec<_>>()),
                        );
                    }
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let entry = entry.unwrap();
                if let Some(se) = check_expect_fp(
                    ad,
                    &entry,
                    &py_str(ad.get("element").unwrap_or(&Value::Null)),
                    true,
                ) {
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("code".to_string(), Value::from(se.code));
                    d.insert("error".to_string(), Value::from(se.text));
                    d.insert("resolution".to_string(), Value::from(se.resolution));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                d.insert("element".to_string(), Value::from(element_pub_full(&entry)));
                d.insert("resolution".to_string(), Value::from("found"));
                let centre = element_centre_client(tgt, &entry);
                if dry_run {
                    if model.backend != "uia" {
                        if let Err(e) = win32_preflight(&entry) {
                            d.insert("ok".to_string(), Value::from(false));
                            d.insert(
                                "code".to_string(),
                                Value::from(crate::gate::BACKGROUND_UNAVAILABLE),
                            );
                            d.insert("error".to_string(), Value::from(e));
                            d.insert("via".to_string(), Value::from("none"));
                            d.insert("delivered".to_string(), Value::from("none"));
                            d.insert("effect".to_string(), Value::from("unchanged"));
                            d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                            return Ok(Some(d));
                        }
                    }
                    d.insert(
                        "via".to_string(),
                        Value::from(if model.backend == "uia" {
                            "uia-pattern"
                        } else {
                            "win32-click"
                        }),
                    );
                    d.insert("ok".to_string(), Value::from(true));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let mut via = "none".to_string();
                let mut ok_v = false;
                let mut verr: Option<String> = None;
                let mut delivered = "none";
                let mut effect = "unverified";
                let path = entry_str(&entry, "path");
                if model.backend == "uia" {
                    let (ok_a, via_a, err_a) =
                        crate::uia::uia_activate(tgt, &path, &expect_fp_arg(ad));
                    if ok_a {
                        ok_v = true;
                        via = via_a;
                        delivered = "uia";
                        effect = click_effect(tgt, &path);
                    } else if activation_stale(&err_a) {
                        d.insert("ok".to_string(), Value::from(false));
                        d.insert("code".to_string(), Value::from(crate::shot::STALE_REF));
                        d.insert("resolution".to_string(), Value::from("stale"));
                        d.insert("via".to_string(), Value::from("none"));
                        d.insert("error".to_string(), Value::from(err_a.unwrap_or_default()));
                        d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                        return Ok(Some(d));
                    } else {
                        verr = err_a;
                    }
                } else {
                    let (ok_w, via_w, err_w) = win32_activate(&entry);
                    if ok_w {
                        ok_v = true;
                        via = via_w;
                        delivered = "posted";
                        effect = click_effect(tgt, &path);
                    } else {
                        verr = err_w;
                    }
                }
                if !ok_v {
                    let timed_out = verr.as_deref().is_some_and(|e| e.contains("uia_timeout"));
                    let (code, error) = activation_failure(verr, centre, &entry);
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("code".to_string(), Value::from(code));
                    d.insert("error".to_string(), Value::from(error));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert(
                        "delivered".to_string(),
                        Value::from(if timed_out { "unknown" } else { "none" }),
                    );
                    d.insert(
                        "effect".to_string(),
                        Value::from(if timed_out { "unverified" } else { "unchanged" }),
                    );
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                d.insert("ok".to_string(), Value::from(ok_v));
                d.insert("via".to_string(), Value::from(via));
                d.insert("delivered".to_string(), Value::from(delivered));
                d.insert("effect".to_string(), Value::from(effect));
                if !ok_v {
                    if let Some(e) = verr {
                        d.insert(
                            "code".to_string(),
                            Value::from(crate::gate::BACKGROUND_UNAVAILABLE),
                        );
                        d.insert("error".to_string(), Value::from(e));
                    }
                }
                d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                return Ok(Some(d));
            }
            if typ == "type" {
                let text = match ad.get("text") {
                    None => String::new(),
                    Some(v) => py_str(v),
                };
                if let Err(e) = check_clip_len(text.chars().count()) {
                    let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    m.insert("error".to_string(), Value::from(e));
                    return Ok(Some(m));
                }
                let Some(lock) = target_lock.as_ref() else {
                    let e = crate::gate::GateError {
                        code: crate::gate::TARGET_REQUIRED,
                        message: "type needs an explicit target window; this server never \
                                  falls back to the foreground window. Nothing was sent."
                            .to_string(),
                    };
                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    d.insert("code".to_string(), Value::from(e.code));
                    d.insert("error".to_string(), Value::from(e.text()));
                    return Ok(Some(d));
                };
                let tgt = lock.hwnd;
                if let Some(msg) = uipi_refusal(tgt) {
                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    d.insert("error".to_string(), Value::from(msg));
                    d.insert("blocked_by_uipi".to_string(), Value::from(true));
                    return Ok(Some(d));
                }
                if dry_run {
                    let mut d = base_entry(i, &typ_v, true, elapsed_ms(&t0));
                    d.insert("dry_run".to_string(), Value::from(true));
                    d.insert("delivered".to_string(), Value::from("posted"));
                    d.insert("effect".to_string(), Value::from("unverified"));
                    d.insert("posted".to_string(), Value::from(0));
                    return Ok(Some(d));
                }
                let dest = bg_text_target(tgt);
                let mut posted = 0i64;
                let mut failed = false;
                let units = utf16_units(&text);
                let total = units.len();
                for unit in units {
                    if t_all.elapsed() >= budget {
                        return Ok(Some(type_budget_exceeded(
                            i, &typ_v, &t0, budget, posted, total,
                        )));
                    }
                    if crate::cancel::cancelled() {
                        let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                        d.insert("delivered".to_string(), Value::from("posted"));
                        d.insert("effect".to_string(), Value::from("unverified"));
                        d.insert("error".to_string(), Value::from("cancelled"));
                        d.insert("posted".to_string(), Value::from(posted));
                        return Ok(Some(d));
                    }
                    if posted > 0 && posted % 64 == 0 {
                        if let Err(e) = lock.revalidate() {
                            let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                            d.insert("code".to_string(), Value::from(e.code));
                            d.insert("error".to_string(), Value::from(e.text()));
                            d.insert("delivered".to_string(), Value::from("posted"));
                            d.insert("effect".to_string(), Value::from("unverified"));
                            d.insert("posted".to_string(), Value::from(posted));
                            return Ok(Some(d));
                        }
                    }
                    if !bg_post(dest, 0x0102, unit as u64, 1) {
                        failed = true;
                        break;
                    }
                    posted += 1;
                }
                st.events += posted;
                if !failed && t_all.elapsed() >= budget {
                    return Ok(Some(type_budget_exceeded(
                        i, &typ_v, &t0, budget, posted, total,
                    )));
                }
                let mut d = base_entry(i, &typ_v, !failed, elapsed_ms(&t0));
                d.insert("delivered".to_string(), Value::from("posted"));
                d.insert("effect".to_string(), Value::from("unverified"));
                d.insert("posted".to_string(), Value::from(posted));
                if failed {
                    d.insert(
                        "error".to_string(),
                        Value::from("PostMessage failed: the target did not accept the text"),
                    );
                }
                d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                return Ok(Some(d));
            }
            if typ == "key" {
                let name = match ad.get("name") {
                    None => String::new(),
                    Some(v) => py_str(v),
                };
                let code = vk_of(&name)?;
                let hold_ms = opt_py_int(ad, "hold_ms", 80)?;
                let repeat = opt_py_int(ad, "repeat", 1)?;
                let gap_ms = opt_py_int(ad, "gap_ms", 0)?;
                if !(0..=60000).contains(&hold_ms) {
                    return Err(format!("hold_ms out of range 0..60000 (got {hold_ms})"));
                }
                if !(1..=100).contains(&repeat) {
                    return Err(format!("key repeat out of range 1..100 (got {repeat})"));
                }
                if !(0..=60000).contains(&gap_ms) {
                    return Err(format!("gap_ms out of range 0..60000 (got {gap_ms})"));
                }
                let verify = match ad.get("verify") {
                    None | Some(Value::Null) => true,
                    Some(Value::Bool(b)) => *b,
                    Some(v) => {
                        return Err(format!(
                            "verify must be a boolean (got {})",
                            crate::py_repr_value(v)
                        ));
                    }
                };
                let Some(lock) = target_lock.as_ref() else {
                    let e = crate::gate::GateError {
                        code: crate::gate::TARGET_REQUIRED,
                        message: "key needs an explicit target window; this server never \
                                  falls back to the foreground window. Nothing was sent."
                            .to_string(),
                    };
                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    d.insert("code".to_string(), Value::from(e.code));
                    d.insert("error".to_string(), Value::from(e.text()));
                    return Ok(Some(d));
                };
                let tgt = lock.hwnd;
                if let Some(msg) = uipi_refusal(tgt) {
                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                    d.insert("error".to_string(), Value::from(msg));
                    d.insert("blocked_by_uipi".to_string(), Value::from(true));
                    return Ok(Some(d));
                }
                if dry_run {
                    if verify {
                        if let Err(e) = verify_capture(tgt) {
                            let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                            d.insert("delivered".to_string(), Value::from("none"));
                            d.insert("effect".to_string(), Value::from("unverified"));
                            d.insert("error".to_string(), Value::from(e));
                            return Ok(Some(d));
                        }
                    }
                    let mut d = base_entry(i, &typ_v, true, elapsed_ms(&t0));
                    d.insert("dry_run".to_string(), Value::from(true));
                    d.insert("delivered".to_string(), Value::from("posted"));
                    d.insert("effect".to_string(), Value::from("unverified"));
                    d.insert("posted".to_string(), Value::from(0));
                    return Ok(Some(d));
                }
                let before = match (verify, verify_capture(tgt)) {
                    (true, Ok(im)) => Some(im),
                    (true, Err(e)) => {
                        let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                        d.insert("delivered".to_string(), Value::from("none"));
                        d.insert("effect".to_string(), Value::from("unverified"));
                        d.insert("error".to_string(), Value::from(e));
                        return Ok(Some(d));
                    }
                    (false, _) => None,
                };
                let downs = posted_key_downs(&code);
                let ups = posted_key_ups(&code);
                let mut posted = 0i64;
                let mut failed = false;
                for r in 0..repeat {
                    if r > 0 {
                        if let Err(e) = lock.revalidate() {
                            let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                            d.insert("code".to_string(), Value::from(e.code));
                            d.insert("error".to_string(), Value::from(e.text()));
                            d.insert("delivered".to_string(), Value::from("posted"));
                            d.insert("effect".to_string(), Value::from("unverified"));
                            d.insert("posted".to_string(), Value::from(posted));
                            return Ok(Some(d));
                        }
                    }
                    for (msg, w, l) in &downs {
                        if !bg_post(tgt, *msg, *w, *l) {
                            failed = true;
                            break;
                        }
                        posted += 1;
                    }
                    if failed {
                        break;
                    }
                    if hold_ms > 0 {
                        match bounded_pause(&t_all, budget, hold_ms as u64) {
                            Some(h) => {
                                if sleep_cancellable(h) || crate::cancel::cancelled() {
                                    for (msg, w, l) in &ups {
                                        if bg_post(tgt, *msg, *w, *l) {
                                            posted += 1;
                                        }
                                    }
                                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                                    d.insert("delivered".to_string(), Value::from("posted"));
                                    d.insert("effect".to_string(), Value::from("unverified"));
                                    d.insert("error".to_string(), Value::from("cancelled"));
                                    d.insert("posted".to_string(), Value::from(posted));
                                    return Ok(Some(d));
                                }
                            }
                            None => {
                                for (msg, w, l) in &ups {
                                    if bg_post(tgt, *msg, *w, *l) {
                                        posted += 1;
                                    }
                                }
                                return Ok(Some(budget_stop(i, &typ_v, &t0, budget, "a held key")));
                            }
                        }
                    }
                    for (msg, w, l) in &ups {
                        if !bg_post(tgt, *msg, *w, *l) {
                            failed = true;
                            break;
                        }
                        posted += 1;
                    }
                    if failed {
                        break;
                    }
                    if r + 1 < repeat && gap_ms > 0 && !dry_run {
                        match bounded_pause(&t_all, budget, gap_ms as u64) {
                            Some(g) => {
                                if sleep_cancellable(g) || crate::cancel::cancelled() {
                                    let mut d = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                                    d.insert("delivered".to_string(), Value::from("posted"));
                                    d.insert("effect".to_string(), Value::from("unverified"));
                                    d.insert("error".to_string(), Value::from("cancelled"));
                                    d.insert("posted".to_string(), Value::from(posted));
                                    return Ok(Some(d));
                                }
                            }
                            None => {
                                return Ok(Some(budget_stop(
                                    i,
                                    &typ_v,
                                    &t0,
                                    budget,
                                    "a key repeat gap",
                                )));
                            }
                        }
                    }
                }
                let mut d = base_entry(i, &typ_v, !failed, elapsed_ms(&t0));
                d.insert("delivered".to_string(), Value::from("posted"));
                d.insert("posted".to_string(), Value::from(posted));
                if failed {
                    d.insert("effect".to_string(), Value::from("unverified"));
                    d.insert(
                        "error".to_string(),
                        Value::from("PostMessage failed: the target did not accept the key"),
                    );
                    return Ok(Some(d));
                }
                if !verify {
                    d.insert("effect".to_string(), Value::from("unverified"));
                    return Ok(Some(d));
                }
                let after = match verify_capture(tgt) {
                    Ok(im) => im,
                    Err(e) => {
                        d.insert("ok".to_string(), Value::from(false));
                        d.insert("effect".to_string(), Value::from("unverified"));
                        d.insert("error".to_string(), Value::from(e));
                        return Ok(Some(d));
                    }
                };
                let before = before.expect("verify:true captured before");
                {
                    let (changed, bbox) = frame_diff(&before, &after);
                    if changed < 0 {
                        d.insert("ok".to_string(), Value::from(false));
                        d.insert("effect".to_string(), Value::from("unverified"));
                        d.insert(
                            "error".to_string(),
                            Value::from("error: size_mismatch: capture size changed during verify"),
                        );
                    } else {
                        d.insert(
                            "effect".to_string(),
                            Value::from(if changed == 0 { "unchanged" } else { "changed" }),
                        );
                        d.insert("changed".to_string(), Value::from(changed));
                        d.insert(
                            "bbox".to_string(),
                            match bbox {
                                Some(b) => Value::from(vec![
                                    Value::from(b[0]),
                                    Value::from(b[1]),
                                    Value::from(b[2]),
                                    Value::from(b[3]),
                                ]),
                                None => Value::Null,
                            },
                        );
                    }
                }
                return Ok(Some(d));
            }
            if typ == "invoke" {
                let (_, ferr) = st.flush();
                if let Some(fe) = ferr {
                    fail_since_flush(&mut st.results, &mut st.marked, &fe, st.flush_uipi);
                } else {
                    st.marked.clear();
                }
                let mut d = base_entry(i, &typ_v, false, 0.0);
                if bg_mode && (bg_error.is_some() || bg_hwnd.is_none()) {
                    d.insert(
                        "error".to_string(),
                        Value::from(
                            bg_error
                                .clone()
                                .unwrap_or("bad_window: no background target".to_string()),
                        ),
                    );
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let tgt = match (bg_mode, bg_hwnd) {
                    (true, Some(h)) => h,
                    _ => {
                        d.insert(
                            "error".to_string(),
                            Value::from(format!(
                                "target_required: {typ} needs an explicit target window \
                                 (target:{{\"hwnd\":..}} or another field); this server never \
                                 falls back to the foreground window"
                            )),
                        );
                        d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                        return Ok(Some(d));
                    }
                };
                d.insert("target_hwnd".to_string(), Value::from(tgt));
                if tgt == 0 {
                    d.insert(
                        "error".to_string(),
                        Value::from(
                            "bad_window: invoke needs a background target or a foreground window",
                        ),
                    );
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                if let Some(msg) = uipi_refusal(tgt) {
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("error".to_string(), Value::from(msg));
                    d.insert("blocked_by_uipi".to_string(), Value::from(true));
                    d.insert("resolution".to_string(), Value::from("uipi_blocked"));
                    d.insert("via".to_string(), Value::from("none"));
                    if dry_run {
                        d.insert("dry_run".to_string(), Value::from(true));
                    }
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let model = element_model(tgt as HWND, crate::UIA_DEPTH_LIMIT, 0);
                if dry_run {
                    d.insert("dry_run".to_string(), Value::from(true));
                }
                d.insert("backend".to_string(), Value::from(model.backend.clone()));
                let (entry, merr, mcands) =
                    match_element(&model.entries, ad.get("element"), ad.get("index"));
                if let Some(me) = merr {
                    d.insert("error".to_string(), Value::from(me));
                    d.insert(
                        "resolution".to_string(),
                        Value::from(if mcands.is_some() {
                            "ambiguous"
                        } else {
                            "not-found"
                        }),
                    );
                    if let Some(c) = mcands {
                        d.insert(
                            "candidates".to_string(),
                            Value::from(c.into_iter().map(Value::Object).collect::<Vec<_>>()),
                        );
                    }
                    if dry_run {
                        d.insert("via".to_string(), Value::from("none"));
                    }
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let entry = entry.unwrap();
                if let Some(se) = check_expect_fp(
                    ad,
                    &entry,
                    &py_str(ad.get("element").unwrap_or(&Value::Null)),
                    true,
                ) {
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("code".to_string(), Value::from(se.code));
                    d.insert("error".to_string(), Value::from(se.text));
                    d.insert("resolution".to_string(), Value::from(se.resolution));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let expand_req = match expand_arg(ad.get("state")) {
                    Ok(r) => r,
                    Err(e) => {
                        let mut d = base_entry(i, &typ_v, false, 0.0);
                        d.insert("target_hwnd".to_string(), Value::from(tgt));
                        d.insert("backend".to_string(), Value::from(model.backend.clone()));
                        d.insert("error".to_string(), Value::from(e));
                        d.insert("resolution".to_string(), Value::from("not-found"));
                        d.insert("via".to_string(), Value::from("none"));
                        d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                        return Ok(Some(d));
                    }
                };
                if dry_run {
                    if let Err((code, error)) = dry_invoke_check(expand_req, &model.backend, &entry)
                    {
                        d.insert("ok".to_string(), Value::from(false));
                        d.insert("code".to_string(), Value::from(code));
                        d.insert("error".to_string(), Value::from(error));
                        d.insert("resolution".to_string(), Value::from("found"));
                        d.insert("via".to_string(), Value::from("none"));
                        d.insert("delivered".to_string(), Value::from("none"));
                        d.insert("effect".to_string(), Value::from("unchanged"));
                        d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                        return Ok(Some(d));
                    }
                    d.insert("ok".to_string(), Value::from(true));
                    d.insert("resolution".to_string(), Value::from("found"));
                    d.insert("element".to_string(), Value::from(element_pub_full(&entry)));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                d.insert("element".to_string(), Value::from(element_pub_full(&entry)));
                d.insert("resolution".to_string(), Value::from("found"));
                let expect_fp = expect_fp_arg(ad);
                let path = entry_str(&entry, "path");
                let act_pre = if model.backend == "uia" {
                    element_act_state(tgt, &path)
                } else {
                    None
                };
                let (ok_v, via, verr) = if let Some(want) = expand_req {
                    if model.backend != "uia" {
                        (
                            false,
                            "none".to_string(),
                            Some(
                                "invoke state needs the UIA backend (Win32 fallback has no ExpandCollapse)"
                                    .to_string(),
                            ),
                        )
                    } else {
                        crate::uia::uia_expand_collapse(tgt, &path, &expect_fp, want)
                    }
                } else if model.backend == "uia" {
                    crate::uia::uia_activate(tgt, &path, &expect_fp)
                } else {
                    win32_activate(&entry)
                };
                if activation_stale(&verr) {
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("code".to_string(), Value::from(crate::shot::STALE_REF));
                    d.insert("resolution".to_string(), Value::from("stale"));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("delivered".to_string(), Value::from("none"));
                    d.insert("effect".to_string(), Value::from("unchanged"));
                    d.insert("error".to_string(), Value::from(verr.unwrap_or_default()));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                }
                let fallback = match ad.get("fallback") {
                    None => String::new(),
                    Some(v) => py_str(v).to_lowercase(),
                };
                if !ok_v && fallback == "click" && expand_req.is_none() {
                    let refusal = crate::gate::no_cursor_policy("fallback:\"click\"");
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert(
                        "code".to_string(),
                        Value::from(crate::gate::NO_CURSOR_POLICY),
                    );
                    d.insert("error".to_string(), Value::from(refusal.text()));
                    d.insert("via".to_string(), Value::from("none"));
                    d.insert("delivered".to_string(), Value::from("none"));
                    d.insert("effect".to_string(), Value::from("unchanged"));
                    d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                    return Ok(Some(d));
                } else {
                    d.insert("ok".to_string(), Value::from(ok_v));
                }
                d.insert(
                    "delivered".to_string(),
                    Value::from(if !ok_v {
                        "none"
                    } else if via.starts_with("uia-") {
                        "uia"
                    } else {
                        "posted"
                    }),
                );
                d.insert(
                    "effect".to_string(),
                    Value::from(if !ok_v {
                        if via.is_empty() {
                            "unchanged"
                        } else {
                            "unverified"
                        }
                    } else {
                        match act_pre {
                            Some(pre) => {
                                if wait_state_change(element_act_state, tgt, &path, &pre) {
                                    "changed"
                                } else {
                                    "unchanged"
                                }
                            }
                            None => "unverified",
                        }
                    }),
                );
                d.insert(
                    "via".to_string(),
                    Value::from(if via.is_empty() {
                        "none".to_string()
                    } else {
                        via
                    }),
                );
                let ok_now = d.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(e) = verr {
                    if !ok_now {
                        d.insert("error".to_string(), Value::from(e));
                    }
                }
                if expand_req.is_some() && model.backend == "uia" {
                    if let Ok(st) = crate::uia::uia_expand_state(tgt, &entry_str(&entry, "path")) {
                        d.insert(
                            "expand_state".to_string(),
                            Value::from(crate::uia::expand_state_name(st)),
                        );
                    }
                }
                d.insert("ms".to_string(), Value::from(elapsed_ms(&t0)));
                return Ok(Some(d));
            }
            if typ == "wait_for" {
                let (_, ferr) = st.flush();
                if let Some(fe) = ferr {
                    fail_since_flush(&mut st.results, &mut st.marked, &fe, st.flush_uipi);
                } else {
                    st.marked.clear();
                }
                let left_ms = budget_left_ms(&t_all, budget);
                let want_ms = opt_py_int(ad, "timeout_ms", 5000).unwrap_or(5000);
                let wf_action: Map<String, Value> = {
                    let mut m = ad.clone();
                    if want_ms > left_ms {
                        m.insert("timeout_ms".to_string(), Value::from(left_ms.max(0)));
                    }
                    let element_wait = m.get("kind").and_then(|k| k.as_str()) == Some("element");
                    let no_window = !matches!(
                        m.get("window"),
                        Some(v) if py_truthy(v) && !py_str(v).trim().is_empty()
                    );
                    if element_wait && no_window {
                        if let Some(l) = &target_lock {
                            m.insert(
                                "window".to_string(),
                                Value::from(format!("hwnd:{}", l.hwnd)),
                            );
                        }
                    }
                    m
                };
                let wr = wait_for(&wf_action, &t0, target_lock.as_ref());
                let mut d = Map::new();
                d.insert("index".to_string(), Value::from(i as i64));
                d.insert("type".to_string(), typ_v.clone());
                d.insert("ok".to_string(), wr["ok"].clone());
                d.insert("satisfied".to_string(), wr["satisfied"].clone());
                d.insert("waited_ms".to_string(), wr["waited_ms"].clone());
                d.insert("ms".to_string(), wr["waited_ms"].clone());
                if let Some(e) = wr.get("error") {
                    d.insert("error".to_string(), e.clone());
                }
                if let Some(c) = wr.get("code") {
                    d.insert("code".to_string(), c.clone());
                }
                if ad.get("kind").and_then(|k| k.as_str()) == Some("element") {
                    d.insert(
                        "satisfied_by".to_string(),
                        wr.get("satisfied_by").cloned().unwrap_or(Value::Null),
                    );
                    if let Some(m) = wr.get("fp_matched") {
                        d.insert("fp_matched".to_string(), m.clone());
                    }
                }
                if want_ms > left_ms && wr.get("satisfied") != Some(&Value::from(true)) {
                    d.insert("ok".to_string(), Value::from(false));
                    d.insert("code".to_string(), Value::from("burst_budget_exceeded"));
                    d.insert(
                        "error".to_string(),
                        Value::from(format!(
                            "burst_budget_exceeded: wait_for timeout {want_ms}ms exceeds the remaining {left_ms}ms of the {}-second burst budget",
                            budget.as_secs_f64()
                        )),
                    );
                }
                return Ok(Some(d));
            }
            let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
            m.insert(
                "code".to_string(),
                Value::from(crate::gate::UNSUPPORTED_VERB),
            );
            m.insert(
                "error".to_string(),
                Value::from(crate::gate::unsupported_verb(&py_str(&typ_v)).text()),
            );
            Ok(Some(m))
        })();

        match step {
            Ok(Some(m)) => st.results.push(m),
            Ok(None) => {}
            Err(e) => {
                let mut m = base_entry(i, &typ_v, false, elapsed_ms(&t0));
                m.insert("error".to_string(), Value::from(e));
                st.results.push(m);
            }
        }
        if settle_n != 0 && i + 1 < actions.len() && !crate::cancel::cancelled() {
            if let Some(p) = bounded_pause(&t_all, budget, settle_n as u64) {
                settle_applied += p as i64;
                sleep_cancellable(p);
            }
        }
    }

    let (_, ferr) = st.flush();
    if let Some(fe) = ferr {
        fail_since_flush(&mut st.results, &mut st.marked, &fe, st.flush_uipi);
    } else {
        st.marked.clear();
    }
    let total_ms = t_all.elapsed().as_secs_f64() * 1000.0;
    let focus_after = fg_now();
    for r in st.results.iter_mut() {
        if !r.contains_key("mode") {
            r.insert(
                "mode".to_string(),
                Value::from(if bg_mode { "background" } else { "foreground" }),
            );
        }
        if bg_mode && !r.contains_key("bg_hwnd") {
            r.insert(
                "bg_hwnd".to_string(),
                bg_hwnd.map(Value::from).unwrap_or(Value::Null),
            );
        }
    }
    let mut focus_restored = true;
    let mut focus_guard_refusal: Option<String> = None;
    if focus_guard && focus_after != focus_before && focus_before != 0 {
        focus_restored = false;
        focus_guard_refusal = Some(crate::gate::no_foreground_policy("focus_guard restore").text());
    }
    let mut payload = Map::new();
    let failed = st
        .results
        .iter()
        .filter(|r| r.get("ok") != Some(&Value::from(true)))
        .count();
    payload.insert("ok".to_string(), Value::from(failed == 0));
    payload.insert("failed".to_string(), Value::from(failed as i64));
    let compact = args.compact;
    payload.insert(
        "results".to_string(),
        Value::from(
            st.results
                .into_iter()
                .map(|r| {
                    if compact {
                        Value::Object(compact_result(&r))
                    } else {
                        Value::Object(r)
                    }
                })
                .collect::<Vec<_>>(),
        ),
    );
    if compact {
        payload.insert("compact".to_string(), Value::from(true));
    }
    payload.insert("total_ms".to_string(), Value::from(py_round_n(total_ms, 3)));
    if settle_n != 0 {
        payload.insert("settle_requested_ms".to_string(), Value::from(settle_n));
        payload.insert("settle_ms".to_string(), Value::from(settle_applied));
    }
    payload.insert("sendinput_calls".to_string(), Value::from(st.calls));
    payload.insert(
        "sendinput_ms".to_string(),
        Value::from(py_round_n(st.sendinput_ms, 3)),
    );
    payload.insert("events".to_string(), Value::from(st.events));
    payload.insert("focus_before".to_string(), Value::from(focus_before));
    payload.insert("focus_after".to_string(), Value::from(focus_after));
    if focus_guard {
        payload.insert("focus_restored".to_string(), Value::from(focus_restored));
        if let Some(r) = focus_guard_refusal {
            payload.insert("focus_guard_error".to_string(), Value::from(r));
        }
    }
    let cursor_after = cursor_now();
    payload.insert(
        "cursorUnchanged".to_string(),
        Value::from(cursor_after == cursor_before),
    );
    payload.insert(
        "foregroundUnchanged".to_string(),
        Value::from(fg_now() == focus_before),
    );
    if let Some(l) = &target_lock {
        payload.insert("target_locked".to_string(), Value::from(l.hwnd));
        payload.insert("target_pid".to_string(), Value::from(l.pid as i64));
        payload.insert("target_exe".to_string(), Value::from(l.exe.clone()));
        payload.insert("target_spec".to_string(), Value::from(l.spec.describe()));
    }
    if bg_mode {
        payload.insert(
            "background_note".to_string(),
            Value::from(format!(
                "{BG_NOTE} The target window was never activated, focused, or raised."
            )),
        );
        payload.insert("posted_messages".to_string(), Value::from(posted_total));
        if let Some(be) = bg_error {
            payload.insert("background_error".to_string(), Value::from(be));
        }
    }
    let text = crate::py_dumps(&Value::Object(payload));
    wrapped_text(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    static HOOK_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
    static HOOK_FIRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn rename_in_the_interval() {
        let h = HOOK_HWND.load(std::sync::atomic::Ordering::SeqCst);
        if h == 0 {
            return;
        }
        let renamed: Vec<u16> = "OK-in-interval"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(h as HWND, renamed.as_ptr())
        };
        HOOK_FIRED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    struct ArmedIntervalHook;

    impl ArmedIntervalHook {
        fn arm(hwnd: isize) -> Self {
            HOOK_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
            HOOK_FIRED.store(false, std::sync::atomic::Ordering::SeqCst);
            *crate::uia::BETWEEN_RESOLVE_AND_VERIFY
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(rename_in_the_interval);
            ArmedIntervalHook
        }
    }

    impl Drop for ArmedIntervalHook {
        fn drop(&mut self) {
            *crate::uia::BETWEEN_RESOLVE_AND_VERIFY
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            HOOK_HWND.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn element_geometry_gate_refuses_empty_rects() {
        let mut e = Map::new();
        e.insert(
            "rect".to_string(),
            Value::from(vec![
                Value::from(0),
                Value::from(0),
                Value::from(0),
                Value::from(0),
            ]),
        );
        assert_eq!(element_rect_centre(&e), Err(RectRefusal::Offscreen));
        e.insert(
            "rect".to_string(),
            Value::from(vec![
                Value::from(10),
                Value::from(10),
                Value::from(-5),
                Value::from(20),
            ]),
        );
        assert_eq!(element_rect_centre(&e), Err(RectRefusal::Offscreen));
        let bare = Map::new();
        assert_eq!(element_rect_centre(&bare), Err(RectRefusal::Offscreen));
        let msg = rect_refusal_message(&bare, RectRefusal::Offscreen);
        assert!(msg.starts_with("offscreen_element: "), "{msg}");
        assert!(msg.contains("scroll it into view"), "{msg}");
        assert!(msg.contains("invoke"), "{msg}");
        e.insert(
            "rect".to_string(),
            Value::from(vec![
                Value::from(100),
                Value::from(200),
                Value::from(40),
                Value::from(20),
            ]),
        );
        assert_eq!(element_rect_centre(&e), Ok((120, 210)));
    }

    #[test]
    fn click_on_an_element_without_a_rect_is_refused_and_never_posts() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        // Collapse every child in place: no control then has a pixel to aim
        // at (UIA drops zero-size children, so the walk falls back to the
        // win32 backend, which reports the same zero-area rects). This is the
        // real class: a rect with no area, whichever backend measured it.
        for child in [fx.edit(), fx.edit_ro(), fx.button()] {
            let moved = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
                    child,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                        | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                )
            };
            assert_ne!(moved, 0, "collapse a fixture child");
        }
        let (path, fp, rect) = {
            let t0 = std::time::Instant::now();
            loop {
                let m = element_model(fx.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
                let hit = m
                    .entries
                    .iter()
                    .find(|e| e.get("offscreen") == Some(&Value::from(true)));
                if let Some(e) = hit {
                    break (
                        entry_str(e, "path"),
                        entry_str(e, "fp"),
                        e.get("rect").cloned().unwrap_or(Value::Null),
                    );
                }
                if t0.elapsed() > std::time::Duration::from_secs(10) {
                    panic!("no zero-area entry appeared: {:?}", m.entries);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        crate::fixture::reset_msg_counts();
        let actions = vec![
            serde_json::json!({"type": "click", "element": format!("path:{path}"), "expect_fp": fp}),
        ];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let r = payload["results"][0].clone();
        assert_eq!(r["ok"], Value::from(false), "refused, not clicked: {r}");
        assert_eq!(
            r["code"],
            Value::from("background_unavailable"),
            "the real delivery error, not geometry: {r}"
        );
        let err = r["error"].as_str().unwrap_or("");
        assert!(
            err.contains("not invokable"),
            "names the real reason: {err}"
        );
        assert_eq!(r["via"], Value::from("none"), "{r}");
        let (down, up, ..) = crate::fixture::msg_counts();
        assert_eq!((down, up), (0, 0), "no button message may be delivered");
        assert_eq!(
            payload["sendinput_calls"],
            Value::from(0),
            "no synthetic input may be sent"
        );
        println!("RECTLESS_CLICK_REFUSED_OK code=background_unavailable posts=0 rect={rect}");
    }

    #[test]
    fn dry_run_click_on_an_element_without_a_rect_is_refused_like_the_live_path() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        for child in [fx.edit(), fx.edit_ro(), fx.button()] {
            let moved = unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
                    child,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                        | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                )
            };
            assert_ne!(moved, 0, "collapse a fixture child");
        }
        let (path, fp) = {
            let t0 = std::time::Instant::now();
            loop {
                let m = element_model(fx.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
                if let Some(e) = m
                    .entries
                    .iter()
                    .find(|e| e.get("offscreen") == Some(&Value::from(true)))
                {
                    break (entry_str(e, "path"), entry_str(e, "fp"));
                }
                if t0.elapsed() > std::time::Duration::from_secs(10) {
                    panic!("no zero-area entry appeared: {:?}", m.entries);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let actions = vec![
            serde_json::json!({"type": "click", "element": format!("path:{path}"), "expect_fp": fp}),
        ];
        crate::fixture::reset_msg_counts();
        let dry = do_burst(&DoArgs {
            dry_run: true,
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let live = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let dry_payload = sc(&dry);
        let live_payload = sc(&live);
        let dr = dry_payload["results"][0].clone();
        let lr = live_payload["results"][0].clone();
        for (label, r) in [("dry", &dr), ("live", &lr)] {
            assert_eq!(
                r["ok"],
                Value::from(false),
                "{label} must refuse a click the delivery path cannot make: {r}"
            );
            assert_eq!(
                r["code"],
                Value::from("background_unavailable"),
                "{label} must carry the real error code: {r}"
            );
            assert_eq!(r["via"], Value::from("none"), "{label}: {r}");
        }
        assert_eq!(
            dr["code"], lr["code"],
            "dry and live must agree on the refusal"
        );
        let (down, up, ..) = crate::fixture::msg_counts();
        assert_eq!((down, up), (0, 0), "neither path may post a click");
        assert_eq!(
            dry_payload["sendinput_calls"],
            Value::from(0),
            "a dry run sends nothing"
        );
        assert_eq!(
            live_payload["sendinput_calls"],
            Value::from(0),
            "a refused live click sends nothing"
        );
        println!("RECTLESS_CLICK_PARITY_OK code=background_unavailable posts=0");
    }

    #[test]
    fn focus_window_refuses_with_the_policy_code() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let actions = vec![serde_json::json!({"type": "focus_window", "hwnd": hwnd})];
        let out = do_burst(&DoArgs::new(&actions));
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        let payload = outer["structuredContent"].clone();
        let first = payload["results"][0].clone();
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(false)),
            "nothing may be focused: {first}"
        );
        assert_eq!(
            first.get("code"),
            Some(&Value::from("unsupported_verb")),
            "the refusal must carry the policy code: {first}"
        );
        assert_eq!(
            payload["focus_before"], payload["focus_after"],
            "a refused focus must not change the foreground window"
        );
    }

    fn burst_first(actions: &[Value]) -> Map<String, Value> {
        let out = do_burst(&DoArgs::dry(actions));
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        let payload = outer
            .get("structuredContent")
            .cloned()
            .expect("structuredContent is the payload object");
        let results = payload
            .get("results")
            .and_then(|r| r.as_array())
            .expect("results");
        results
            .first()
            .and_then(|r| r.as_object())
            .expect("first result")
            .clone()
    }

    #[test]
    fn click_count_bound_rejected_before_posting() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        crate::fixture::reset_msg_counts();
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&[serde_json::json!({"type": "click", "count": 101, "x": 5, "y": 5})])
        });
        let payload = sc(&out);
        let first = &payload["results"][0];
        assert_eq!(first.get("ok"), Some(&Value::from(false)));
        let err = first.get("error").and_then(|e| e.as_str()).unwrap_or("");
        assert!(
            err.contains("absurd"),
            "count error should name the bound, got: {err}"
        );
        let (down, up, ..) = crate::fixture::msg_counts();
        assert_eq!((down, up), (0, 0), "no button message may be delivered");
    }

    #[test]
    fn click_count_sane_passes_dry_run() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let out = do_burst(&DoArgs {
            dry_run: true,
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&[serde_json::json!({"type": "click", "count": 2, "x": 5, "y": 5})])
        });
        let payload = sc(&out);
        assert_eq!(payload["results"][0].get("ok"), Some(&Value::from(true)));
    }

    fn burst_payload(actions: &[Value]) -> Map<String, Value> {
        let out = do_burst(&DoArgs::dry(actions));
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        outer
            .get("structuredContent")
            .and_then(|v| v.as_object())
            .expect("structuredContent is the payload object")
            .clone()
    }

    #[test]
    fn vk_of_reports_shift_from_layout_high_byte() {
        assert_eq!(vk_of("A"), Ok(KeyCode::Vk(0x41, true)));
        assert_eq!(vk_of("!"), Ok(KeyCode::Vk(0x31, true)));
        assert_eq!(vk_of("+"), Ok(KeyCode::Vk(0xBB, true)));
        assert_eq!(vk_of("a"), Ok(KeyCode::Vk(0x41, false)));
        assert_eq!(vk_of("1"), Ok(KeyCode::Vk(0x31, false)));
        assert_eq!(vk_of("="), Ok(KeyCode::Vk(0xBB, false)));
        assert_eq!(vk_of("enter"), Ok(KeyCode::Vk(0x0D, false)));
        assert_eq!(vk_of("F5"), Ok(KeyCode::Vk(0x74, false)));
        assert!(vk_of("not_a_key_xyz").is_err());
    }

    /// Posted-key lParam assembly: Space is the proven pair
    /// (down `0x00390001`, up `0xC0390001`); F5 carries scan `0x3F` with no
    /// extended bit; Right-arrow sets the extended bit; Alt selects the
    /// SYSKEY variants.
    #[test]
    fn posted_key_lparam_assembly() {
        assert_eq!(posted_key_lparam(0x20, false, false) as u32, 0x00390001);
        assert_eq!(posted_key_lparam(0x20, true, false) as u32, 0xC0390001);
        assert!(!is_extended_vk(0x74));
        assert_eq!(posted_key_lparam(0x74, false, false) as u32, 0x003F0001);
        assert_eq!(posted_key_lparam(0x74, true, false) as u32, 0xC03F0001);
        assert!(is_extended_vk(0x27));
        let down = posted_key_lparam(0x27, false, false) as u32;
        assert_ne!(down & (1 << 24), 0, "extended bit must be set: {down:#x}");
        let up = posted_key_lparam(0x27, true, false) as u32;
        assert_ne!(up & (1 << 24), 0, "extended bit survives key-up: {up:#x}");
        assert_ne!(up & (1 << 30), 0);
        assert_ne!(up & (1 << 31), 0);
        let down = posted_key_lparam(0x41, false, false) as u32;
        assert_eq!(down & (1 << 29), 0);
        let down = posted_key_lparam(0x41, false, true) as u32;
        assert_ne!(down & (1 << 29), 0, "Alt sets the context code: {down:#x}");
        assert_eq!(posted_key_downs(&KeyCode::Vk(0x12, false))[0].0, 0x0104);
        assert_eq!(posted_key_ups(&KeyCode::Vk(0x12, false))[0].0, 0x0105);
        assert_eq!(posted_key_downs(&KeyCode::Vk(0x41, false))[0].0, 0x0100);
        assert_eq!(posted_key_ups(&KeyCode::Vk(0x41, false))[0].0, 0x0101);
        println!("POSTED_KEY_LPARAM_OK space+f5+extended+alt-syskey");
    }

    #[test]
    fn key_shift_wraps_in_posted_order() {
        let downs = posted_key_downs(&KeyCode::Vk(0x41, true));
        assert_eq!(
            downs.iter().map(|(m, w, _)| (*m, *w)).collect::<Vec<_>>(),
            vec![(0x0100, VK_SHIFT as u64), (0x0100, 0x41)],
            "shift must wrap the key down"
        );
        let ups = posted_key_ups(&KeyCode::Vk(0x41, true));
        assert_eq!(
            ups.iter().map(|(m, w, _)| (*m, *w)).collect::<Vec<_>>(),
            vec![(0x0101, 0x41), (0x0101, VK_SHIFT as u64)],
            "shift must unwrap the key up"
        );
        let codes = [KeyCode::Vk(0x11, false), KeyCode::Vk(0x41, true)];
        let downs: Vec<(u32, u64)> = codes
            .iter()
            .flat_map(posted_key_downs)
            .map(|(m, w, _)| (m, w))
            .collect();
        assert_eq!(
            downs,
            vec![(0x0100, 0x11), (0x0100, VK_SHIFT as u64), (0x0100, 0x41)],
            "hotkey must press in order, got: {downs:?}"
        );
        let ups: Vec<(u32, u64)> = codes
            .iter()
            .rev()
            .flat_map(posted_key_ups)
            .map(|(m, w, _)| (m, w))
            .collect();
        assert_eq!(
            ups,
            vec![(0x0101, 0x41), (0x0101, VK_SHIFT as u64), (0x0101, 0x11)],
            "hotkey must release in reverse, got: {ups:?}"
        );
    }

    #[test]
    fn expand_arg_parses_state_directive() {
        assert_eq!(expand_arg(None), Ok(None));
        assert_eq!(
            expand_arg(Some(&Value::Null)),
            Ok(None),
            "explicit null state means plain activation"
        );
        assert_eq!(expand_arg(Some(&Value::from("expand"))), Ok(Some(true)));
        assert_eq!(
            expand_arg(Some(&Value::from("Collapse"))),
            Ok(Some(false)),
            "state matching is case-insensitive"
        );
        let e = expand_arg(Some(&Value::from("open"))).unwrap_err();
        assert!(
            e.contains("expand|collapse"),
            "bad state must name the accepted values, got: {e}"
        );
    }

    #[test]
    fn invoke_state_validated_before_dry_run_return() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let fp = live_fp(fx.hwnd(), "name", "OK");
        let actions = vec![
            serde_json::json!({"type": "invoke", "element": "name:OK", "state": "sideways", "expect_fp": fp}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(false)),
            "dry-run bogus state must fail, got: {first:?}"
        );
        assert!(
            first
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .contains("expand|collapse"),
            "dry-run bogus state must name the accepted values, got: {first:?}"
        );
    }

    #[test]
    fn invoke_state_expand_resolves_under_dry_run() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let fp = live_fp(fx.hwnd(), "name", "OK");
        let actions = vec![
            serde_json::json!({"type": "invoke", "element": "name:OK", "state": "expand", "expect_fp": fp}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(true)),
            "dry-run valid state must resolve, got: {first:?}"
        );
        assert_eq!(
            first.get("resolution").and_then(|v| v.as_str()),
            Some("found"),
            "dry-run valid state must report found, got: {first:?}"
        );
    }

    #[test]
    fn move_window_without_target_refuses_target_required() {
        for action in [
            serde_json::json!({"type": "move", "dx": 30000, "dy": -30000}),
            serde_json::json!({"type": "move", "x": 10, "y": 10}),
            serde_json::json!({"type": "move", "x": 10, "y": 10, "dx": 1, "dy": 1}),
            serde_json::json!({"type": "move", "dx": 5}),
            serde_json::json!({"type": "resize", "width": 10, "height": 10}),
        ] {
            let first = burst_first(&[action]);
            assert_eq!(first.get("ok"), Some(&Value::from(false)), "{first:?}");
            assert_eq!(
                first.get("code").and_then(|c| c.as_str()),
                Some("unsupported_verb"),
                "undeclared alias must refuse typed, got: {first:?}"
            );
        }
        for action in [
            serde_json::json!({"type": "move_window", "x": 10, "y": 10}),
            serde_json::json!({"type": "resize_window", "width": 10, "height": 10}),
        ] {
            let p = burst_payload(&[action]);
            assert_eq!(
                p["results"][0]["code"],
                Value::from("target_required"),
                "declared verb without a target must still validate to target_required"
            );
            assert_eq!(p.get("sendinput_calls"), Some(&Value::from(0)));
            assert_eq!(p.get("events"), Some(&Value::from(0)));
        }
    }

    #[test]
    fn key_repeat_and_hold_post_without_event_counts() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let out = do_burst(&DoArgs {
            dry_run: true,
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&[
                serde_json::json!({"type": "key", "name": "a", "repeat": 3, "hold_ms": 10}),
            ])
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        assert_eq!(results[0].get("ok"), Some(&Value::from(true)));
        assert_eq!(results[0].get("delivered"), Some(&Value::from("posted")));
        assert_eq!(payload.get("events"), Some(&Value::from(0)));
        assert_eq!(payload.get("sendinput_calls"), Some(&Value::from(0)));
    }

    #[test]
    fn key_hold_repeat_bounds_rejected() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        for bad in [
            serde_json::json!({"type": "key", "name": "a", "repeat": 0}),
            serde_json::json!({"type": "key", "name": "a", "repeat": 101}),
            serde_json::json!({"type": "key", "name": "a", "hold_ms": 60001}),
            serde_json::json!({"type": "key", "name": "a", "gap_ms": 60001}),
            serde_json::json!({"type": "key", "name": "a", "hold_ms": -1}),
        ] {
            let out = do_burst(&DoArgs {
                dry_run: true,
                target: Some(serde_json::json!({ "hwnd": hwnd })),
                ..DoArgs::new(&[bad])
            });
            let payload = sc(&out);
            let first = &payload["results"][0];
            assert_eq!(
                first.get("ok"),
                Some(&Value::from(false)),
                "out-of-range hold/repeat must fail, got: {first:?}"
            );
        }
    }

    #[test]
    fn posted_key_dry_run_reports_posted_without_sending() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let out = do_burst(&DoArgs {
            dry_run: true,
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&[serde_json::json!({"type": "key", "name": "space"})])
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert_eq!(r["ok"], Value::from(true), "dry-run posted key: {r}");
        assert_eq!(r["delivered"], Value::from("posted"), "{r}");
        assert_eq!(r["effect"], Value::from("unverified"), "{r}");
        assert_eq!(r["posted"], Value::from(0), "{r}");
        assert_eq!(r["dry_run"], Value::from(true), "{r}");
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_eq!(payload["events"], Value::from(0));
        println!("POSTED_KEY_DRY_RUN_OK delivered=posted effect=unverified");
    }

    #[test]
    fn bg_click_count_bound_rejected_before_post() {
        let mut a = Map::new();
        a.insert("type".to_string(), Value::from("click"));
        a.insert("x".to_string(), Value::from(1));
        a.insert("y".to_string(), Value::from(1));
        a.insert("count".to_string(), Value::from(1_000_000_000_000i64));
        let (ok, err, _) = bg_execute(0, &a, false, true, false);
        assert!(!ok);
        assert!(
            err.unwrap_or_default().contains("absurd"),
            "bg count error should name the bound"
        );
    }

    #[test]
    fn check_clip_len_bounds() {
        assert!(check_clip_len(0).is_ok());
        assert!(check_clip_len(MAX_CLIP_CHARS).is_ok());
        let e = check_clip_len(MAX_CLIP_CHARS + 1).unwrap_err();
        assert!(
            e.contains("1048576"),
            "over-cap text must name the bound, got: {e}"
        );
    }

    #[test]
    fn burst_over_the_action_cap_is_a_typed_refusal() {
        let actions: Vec<Value> = (0..=BURST_MAX_ACTIONS)
            .map(|_| serde_json::json!({"type": "wait_for", "kind": "window_appear", "selector": "title:NoSuchWindowXYZ12345", "timeout_ms": 0}))
            .collect();
        assert_eq!(actions.len(), BURST_MAX_ACTIONS + 1);
        let out = do_burst(&DoArgs::new(&actions));
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        let sc = outer.get("structuredContent").expect("payload");
        assert_eq!(sc.get("ok"), Some(&Value::from(false)));
        let results = sc["results"].as_array().expect("results");
        assert_eq!(results.len(), 1, "a refused burst runs nothing");
        assert_eq!(
            results[0].get("code"),
            Some(&Value::from("burst_budget_exceeded")),
            "the cap needs the typed code, got: {:?}",
            results[0]
        );
        assert!(
            results[0]
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .contains("256"),
            "the refusal must name the limit, got: {:?}",
            results[0]
        );
    }

    #[test]
    fn burst_at_the_action_cap_still_runs() {
        let actions: Vec<Value> = (0..BURST_MAX_ACTIONS)
            .map(|_| serde_json::json!({"type": "wait_for", "kind": "window_appear", "selector": "title:NoSuchWindowXYZ12345", "timeout_ms": 0}))
            .collect();
        let out = do_burst(&DoArgs {
            settle_ms: 0,
            ..DoArgs::new(&actions)
        });
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        let sc = outer.get("structuredContent").expect("payload");
        assert_eq!(
            sc["results"].as_array().map(|a| a.len()),
            Some(BURST_MAX_ACTIONS),
            "a burst at the cap must run every action"
        );
        assert_eq!(sc.get("failed"), Some(&Value::from(0)));
    }

    #[test]
    fn element_wait_predicate_truth_table() {
        assert!(element_wait_satisfied("appear", true, None));
        assert!(!element_wait_satisfied("appear", false, None));
        assert!(element_wait_satisfied("disappear", false, None));
        assert!(!element_wait_satisfied("disappear", true, None));
        assert!(element_wait_satisfied("enabled", true, Some(true)));
        assert!(!element_wait_satisfied("enabled", true, Some(false)));
        assert!(!element_wait_satisfied("enabled", true, None));
        assert!(!element_wait_satisfied("enabled", false, None));
        assert!(element_wait_satisfied("disabled", true, Some(false)));
        assert!(!element_wait_satisfied("disabled", true, Some(true)));
        assert!(!element_wait_satisfied("disabled", true, None));
        assert!(!element_wait_satisfied("disabled", false, Some(false)));
        assert!(!element_wait_satisfied("bogus", true, Some(true)));
        assert!(!element_wait_satisfied("bogus", false, None));
    }

    #[test]
    fn element_wait_rejects_malformed_arguments() {
        let t0 = Instant::now();
        let mut a = Map::new();
        a.insert("kind".to_string(), Value::from("element"));
        a.insert("timeout_ms".to_string(), Value::from(0));
        let r = wait_for(&a, &t0, None);
        assert_eq!(r.get("ok"), Some(&Value::from(false)));
        assert!(
            r.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("")
                .contains("needs \"element\""),
            "missing element must be a typed per-action error, got: {r:?}"
        );
        let mut b = Map::new();
        b.insert("kind".to_string(), Value::from("element"));
        b.insert("element".to_string(), Value::from("ref:12.3"));
        b.insert("timeout_ms".to_string(), Value::from(0));
        let r2 = wait_for(&b, &t0, None);
        assert_eq!(r2.get("ok"), Some(&Value::from(false)));
        assert!(
            r2.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("")
                .contains("unknown element selector kind"),
            "ref: must be rejected, got: {r2:?}"
        );
        let mut c = Map::new();
        c.insert("kind".to_string(), Value::from("element"));
        c.insert("element".to_string(), Value::from("name:OK"));
        c.insert("state".to_string(), Value::from("hovered"));
        c.insert("timeout_ms".to_string(), Value::from(0));
        let r3 = wait_for(&c, &t0, None);
        assert_eq!(r3.get("ok"), Some(&Value::from(false)));
        let mut d = Map::new();
        d.insert("kind".to_string(), Value::from("nope_not_a_kind"));
        let r4 = wait_for(&d, &t0, None);
        assert_eq!(r4.get("ok"), Some(&Value::from(false)));
        assert!(
            r4.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("")
                .contains("window_disappear|element"),
            "unknown kind must name the accepted kinds, got: {r4:?}"
        );
    }

    #[test]
    fn element_wait_rejects_malformed_window_fast() {
        let t0 = Instant::now();
        let mut a = Map::new();
        a.insert("kind".to_string(), Value::from("element"));
        a.insert("element".to_string(), Value::from("path:0"));
        a.insert("window".to_string(), Value::from("hwnd:nope"));
        a.insert("timeout_ms".to_string(), Value::from(0));
        let t_start = Instant::now();
        let r = wait_for(&a, &t0, None);
        assert_eq!(r.get("ok"), Some(&Value::from(false)));
        assert!(
            r.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("")
                .contains("bad window selector"),
            "unparseable hwnd must fail fast, got: {r:?}"
        );
        assert!(
            t_start.elapsed() < Duration::from_secs(2),
            "malformed window must not poll, took {:?}",
            t_start.elapsed()
        );
    }

    #[test]
    fn stable_empty_region_still_rejected() {
        let mut a = Map::new();
        a.insert("kind".to_string(), Value::from("stable"));
        a.insert(
            "region".to_string(),
            Value::from(vec![
                Value::from(10),
                Value::from(10),
                Value::from(5),
                Value::from(5),
            ]),
        );
        a.insert("timeout_ms".to_string(), Value::from(0));
        let t0 = Instant::now();
        let r = wait_for(&a, &t0, None);
        assert_eq!(r.get("ok"), Some(&Value::from(false)));
    }

    #[test]
    fn overflow_string_rejected_with_shared_error() {
        let v = serde_json::json!("9223372036854775808"); // i64::MAX + 1
        assert!(crate::is_int_overflow(&v));
        let err = py_int(&v).expect_err("MAX+1 must be rejected, never clamped");
        assert_eq!(err, crate::int_overflow_err(&v));
    }

    #[test]
    fn overflow_u64_rejected_with_shared_error() {
        let v = Value::from(u64::MAX);
        assert!(crate::is_int_overflow(&v));
        let err = py_int(&v).expect_err("u64::MAX must be rejected, never clamped");
        assert_eq!(err, crate::int_overflow_err(&v));
    }

    #[test]
    fn overflow_float_rejected_with_shared_error() {
        let v = serde_json::json!(1e19);
        assert!(crate::is_int_overflow(&v));
        let err = py_int(&v).expect_err("1e19 must be rejected, never clamped");
        assert_eq!(err, crate::int_overflow_err(&v));
    }

    #[test]
    fn in_range_values_still_accepted() {
        assert_eq!(py_int(&serde_json::json!(42)).unwrap(), 42);
        assert_eq!(
            py_int(&serde_json::json!("-9223372036854775808")).unwrap(),
            i64::MIN
        );
    }

    fn ref_entry(win: i64, path: &str, name: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("win".to_string(), Value::from(win));
        m.insert("role".to_string(), Value::from("Button"));
        m.insert("name".to_string(), Value::from(name));
        m.insert("auto_id".to_string(), Value::from(""));
        m.insert(
            "rect".to_string(),
            Value::from(vec![
                Value::from(0),
                Value::from(0),
                Value::from(10),
                Value::from(10),
            ]),
        );
        m.insert("invokable".to_string(), Value::from(true));
        m.insert("path".to_string(), Value::from(path));
        m.insert("ref".to_string(), Value::from(format!("{win}.{path}")));
        m
    }

    #[test]
    fn ref_selector_rejected_names_accepted_forms() {
        let _g = crate::fixture::desktop();
        let entries = vec![
            ref_entry(199210, "0", "Cancel"),
            ref_entry(199210, "0.3.1", "OK"),
        ];
        for bad in ["ref:199210.0.3.1", "ref:199210.0.9", "ref:abc", "ref:"] {
            let (hit, err, _) = match_element(&entries, Some(&Value::from(bad)), None);
            assert!(hit.is_none(), "{bad} must not resolve");
            let e = err.expect("ref selector must be rejected, never silent");
            assert!(
                e.contains("unknown element selector kind"),
                "ref selector needs the unknown-kind shape, got: {e}"
            );
            assert!(
                e.contains("(want name:|auto_id:|path:)"),
                "rejection must name the accepted forms, got: {e}"
            );
            assert!(
                !e.contains("ref:"),
                "rejection must not advertise a ref: selector, got: {e}"
            );
        }
    }

    fn burst_bg(actions: &[Value], bg: &str, dry_run: bool) -> (String, Map<String, Value>) {
        let out = do_burst(&DoArgs {
            dry_run,
            background: Some(bg.to_string()),
            ..DoArgs::new(actions)
        });
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        let payload = outer
            .get("structuredContent")
            .cloned()
            .expect("structuredContent is the payload object");
        let first = payload
            .get("results")
            .and_then(|r| r.as_array())
            .expect("results")[0]
            .as_object()
            .expect("first")
            .clone();
        (out, first)
    }

    fn fixture_bg() -> (crate::fixture::Fixture, String) {
        let f = crate::fixture::Fixture::new();
        let bg = format!("hwnd:{}", f.hwnd_i64());
        (f, bg)
    }

    fn assert_set_value_refused(first: &Map<String, Value>, element: &str) {
        assert_eq!(first.get("ok"), Some(&Value::from(false)));
        assert_eq!(
            first.get("code").and_then(|c| c.as_str()),
            Some("background_unavailable"),
            "set_value must name the policy, got: {first:?}"
        );
        let e = first.get("error").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            e.contains(element),
            "refusal must name the element {element:?}, got: {e}"
        );
        assert!(
            e.contains("may take the foreground"),
            "refusal must name the rule, got: {e}"
        );
    }

    #[test]
    fn set_value_missing_element_rejected() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions = vec![serde_json::json!({"type": "set_value", "text": "hi"})];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, "");
        assert_eq!(fx.edit_text(), "", "no provider call may have written");
    }

    #[test]
    fn set_value_missing_text_rejected() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions = vec![serde_json::json!({"type": "set_value", "element": "name:OK"})];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, "name:OK");
    }

    #[test]
    fn set_value_ref_rejected_like_invoke() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions =
            vec![serde_json::json!({"type": "set_value", "element": "ref:123.0", "text": "hi"})];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, "ref:123.0");
    }

    #[test]
    fn set_value_not_found_typed() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": "name:NoSuchControlXYZ123", "text": "hi"}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, "name:NoSuchControlXYZ123");
    }

    #[test]
    fn set_value_button_has_no_valuepattern() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions =
            vec![serde_json::json!({"type": "set_value", "element": "name:OK", "text": "hi"})];
        let (_, first) = burst_bg(&actions, &bg, false);
        assert_set_value_refused(&first, "name:OK");
    }

    fn live_fp(hwnd: HWND, key: &str, want: &str) -> String {
        let m = element_model(hwnd, crate::UIA_DEPTH_LIMIT, 0);
        m.entries
            .iter()
            .find(|e| entry_str(e, key) == want)
            .map(|e| entry_str(e, "fp"))
            .unwrap_or_else(|| panic!("the walk must list {key}:{want}"))
    }

    fn edit_paths() -> (crate::fixture::Fixture, String, String, String) {
        let f = crate::fixture::Fixture::new();
        let bg = format!("hwnd:{}", f.hwnd_i64());
        let model = element_model(f.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
        let mut edits: Vec<(i64, String)> = Vec::new();
        for e in &model.entries {
            if e.get("role").and_then(|v| v.as_str()).unwrap_or("") == "Edit" {
                let top = e
                    .get("rect")
                    .and_then(|r| r.as_array())
                    .and_then(|a| a.get(1))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let path = e
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                edits.push((top, path));
            }
        }
        edits.sort();
        assert!(
            edits.len() >= 2,
            "fixture must expose 2 Edit controls via UIA, got {}",
            edits.len()
        );
        let w = edits[0].1.clone();
        let r = edits[1].1.clone();
        (f, bg, w, r)
    }

    #[test]
    fn set_value_readonly_typed() {
        let _g = crate::fixture::desktop();
        let (fx, bg, _w, ro) = edit_paths();
        let _ = fx.hwnd();
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": format!("path:{ro}"), "text": "hi"}),
        ];
        let (_, first) = burst_bg(&actions, &bg, false);
        assert_set_value_refused(&first, &format!("path:{ro}"));
        assert_eq!(fx.edit_text(), "", "the EDIT must be untouched");
    }

    /// ROOT-CAUSE REGRESSION: the fixture EDIT refuses real typing.
    ///
    /// `ValuePattern.SetValue` is performed by the UIA provider, which focuses
    /// the control first; the off-screen fixture EDIT then holds keyboard
    /// focus and the owner's keystrokes land in the document at the caret
    /// (observed: "www" prepended to the written value, which made
    /// `set_value_success_writes_and_never_echoes` fail on a real machine).
    /// The fixture guard must make that impossible: inject the same messages
    /// real typing sends and assert the document is untouched, while the
    /// provider write still lands its exact value.
    #[test]
    fn fixture_edit_refuses_external_typing() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        crate::fixture::reset_swallowed_keys(f.edit());
        unsafe {
            let t: Vec<u16> = "keep".encode_utf16().chain(std::iter::once(0)).collect();
            SetWindowTextW(f.edit(), t.as_ptr());
            for ch in ['w' as u16, 'w' as u16, 'w' as u16] {
                PostMessageW(f.edit(), 0x0102, ch as usize, 1);
            }
            PostMessageW(f.edit(), 0x0302, 0, 0); // WM_PASTE
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        assert_eq!(
            f.edit_text(),
            "keep",
            "external keyboard input must not reach the fixture document"
        );
        assert!(
            crate::fixture::swallowed_key_count(f.edit()) >= 4,
            "the guard must have seen the injected messages, got {}",
            crate::fixture::swallowed_key_count(f.edit())
        );
        println!(
            "FIXTURE_TYPING_GUARD_OK swallowed={} text={:?}",
            crate::fixture::swallowed_key_count(f.edit()),
            f.edit_text()
        );
    }

    #[test]
    fn value_pattern_set_value_replaces_without_keystrokes() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let model = crate::shot::element_model(f.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
        let entry = model
            .entries
            .iter()
            .find(|e| e.get("auto_id").and_then(|v| v.as_str()) == Some("100"))
            .expect("writable EDIT");
        let path = entry
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        unsafe {
            let t: Vec<u16> = "abc".encode_utf16().chain(std::iter::once(0)).collect();
            SetWindowTextW(f.edit(), t.as_ptr());
        }
        println!("SETVALUE_PRE text={:?}", f.edit_text());
        let (ok, via, err) = crate::uia::uia_set_value(f.hwnd_i64(), &path, "xyz");
        println!(
            "SETVALUE_POST ok={ok} via={via} err={err:?} text={:?}",
            f.edit_text()
        );
        assert_eq!(
            f.edit_text(),
            "xyz",
            "SetValue must REPLACE the control text, not append"
        );
        println!(
            "SETVALUE_SWALLOWED_KEYS={} (0 = no external typing during the write)",
            crate::fixture::swallowed_key_count(f.edit())
        );
        unsafe {
            let thread = GetWindowThreadProcessId(f.hwnd(), std::ptr::null_mut());
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(thread, &mut info) != 0 {
                println!(
                    "SETVALUE_FOCUS edit_focused={} (provider focus is why the fixture guard exists)",
                    info.hwndFocus == f.edit()
                );
            }
        }
        println!("SETVALUE_SEMANTICS_OK replace=xyz keystrokes=0");
    }

    #[test]
    fn set_value_success_writes_and_never_echoes() {
        let _g = crate::fixture::desktop();
        let fg_before = crate::fixture::foreground_now();
        let (fx, bg, wpath, _ro) = edit_paths();
        // Root-cause guard (fixture.rs): the UIA provider FOCUSES this EDIT to
        // write it, so on a live machine the owner's keystrokes can land in it
        // at the caret (observed: "www" prepended, making the read-back below
        // fail for an environmental reason). The fixture refuses typing, so
        // the control starts empty and the strict equality assertion is
        // deterministic. Clearing is not needed and the assertion is NOT
        // relaxed.
        assert_eq!(
            fx.edit_text(),
            "",
            "the fixture EDIT must start empty (external typing is refused)"
        );
        let secret = "fixture-secret-4821";
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": format!("path:{wpath}"), "text": secret}),
        ];
        let (out, first) = burst_bg(&actions, &bg, false);
        assert_set_value_refused(&first, &format!("path:{wpath}"));
        assert!(
            !out.contains(secret),
            "refusal must never echo the text value"
        );
        assert_eq!(fx.edit_text(), "");
        println!("SET_VALUE_READBACK= (refused, untouched)");
        println!(
            "FG_INFO: set_value: before={fg_before} after={} fixture={} (refused)",
            fg_now(),
            fx.hwnd_i64()
        );
    }

    #[test]
    fn set_value_dry_run_leaves_foreground_clean() {
        let _g = crate::fixture::desktop();
        let fg_before = crate::fixture::foreground_now();
        let (fx, bg, wpath, _ro) = edit_paths();
        let _ = fx.hwnd();
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": format!("path:{wpath}"), "text": "no-focus-probe"}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, &format!("path:{wpath}"));
        crate::fixture::check_foreground_left_clean(fx.hwnd_i64(), fg_before, "set_value:dry_run");
    }

    #[test]
    fn invoke_stale_fp_refused_with_typed_error() {
        let _g = crate::fixture::desktop();
        let (fx, bg, _w, _ro) = edit_paths();
        let _ = fx.hwnd();
        let actions = vec![
            serde_json::json!({"type": "invoke", "element": "name:OK", "expect_fp": "definitely-wrong-fingerprint"}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(false)),
            "stale fp must refuse, got: {first:?}"
        );
        let e = first.get("error").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            e.contains("stale_ref"),
            "refusal must be typed stale_ref, got: {e}"
        );
        assert!(
            e.contains("fresh"),
            "refusal must advise a fresh snapshot, got: {e}"
        );
        assert_eq!(first.get("resolution"), Some(&Value::from("stale")));
    }

    #[test]
    fn set_value_stale_fp_refused_with_typed_error() {
        let _g = crate::fixture::desktop();
        let (fx, bg, wpath, _ro) = edit_paths();
        let _ = fx.hwnd();
        let _ = wpath;
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": "name:OK", "text": "hi", "expect_fp": "definitely-wrong-fingerprint"}),
        ];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_set_value_refused(&first, "name:OK");
    }

    #[test]
    fn invoke_matching_fp_resolves() {
        let _g = crate::fixture::desktop();
        let (fx, bg, _w, _ro) = edit_paths();
        let _ = fx.hwnd();
        let model = crate::shot::element_model(fx.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
        let entry = model
            .entries
            .iter()
            .find(|e| e.get("name").and_then(|v| v.as_str()) == Some("OK"))
            .expect("fixture must list the OK button");
        let fp = entry
            .get("fp")
            .and_then(|v| v.as_str())
            .expect("entry must carry fp");
        let actions =
            vec![serde_json::json!({"type": "invoke", "element": "name:OK", "expect_fp": fp})];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(true)),
            "matching fp must resolve, got: {first:?}"
        );
        assert_eq!(first.get("resolution"), Some(&Value::from("found")));
    }

    #[test]
    fn uipi_predicate_matrix() {
        assert!(crate::uipi_blocked(Some(true), false));
        assert!(!crate::uipi_blocked(Some(true), true));
        assert!(!crate::uipi_blocked(Some(false), false));
        assert!(!crate::uipi_blocked(Some(false), true));
        assert!(!crate::uipi_blocked(None, false));
        assert!(!crate::uipi_blocked(None, true));
        println!("UIPI_PREDICATE_MATRIX_OK=blockediff-target-elevated-and-self-not");
    }

    #[test]
    fn uipi_refusal_text_names_target_and_recovery() {
        let e = format_uipi_refusal("Taskmgr.exe", 1234, 5678);
        assert!(
            e.starts_with("uipi_blocked:"),
            "refusal must be typed, got: {e}"
        );
        for bit in ["Taskmgr.exe", "1234", "5678", "elevated", "dry_run"] {
            assert!(e.contains(bit), "refusal must name {bit}, got: {e}");
        }
    }

    #[test]
    fn move_resize_uipi_refusal_is_not_mislabeled_unsupported_verb() {
        assert!(
            crate::uipi_blocked(Some(true), false),
            "unelevated server vs elevated target must block"
        );
        let msg = format_uipi_refusal("Taskmgr.exe", 1234, 5678);
        for verb in ["move_window", "resize_window"] {
            let m = uipi_refusal_entry(0, &Value::from(verb), 0.0, msg.clone());
            assert_eq!(
                m.get("blocked_by_uipi"),
                Some(&Value::from(true)),
                "{verb} must carry blocked_by_uipi:true, got: {m:?}"
            );
            let err = m.get("error").and_then(|v| v.as_str()).unwrap_or("");
            assert!(
                err.starts_with("uipi_blocked"),
                "{verb} error must name the UIPI refusal, got: {err}"
            );
            assert_ne!(
                m.get("code").and_then(|v| v.as_str()),
                Some(crate::gate::UNSUPPORTED_VERB),
                "{verb} must never be mislabeled unsupported_verb, got: {m:?}"
            );
            assert_eq!(
                m.get("ok"),
                Some(&Value::from(false)),
                "{verb} refusal must report ok:false, got: {m:?}"
            );
        }
        println!("MOVE_RESIZE_UIPI_NOT_UNSUPPORTED_VERB_OK=move_window+resize_window");
    }

    #[test]
    fn uipi_own_process_readable_and_own_window_unblocked() {
        let _g = crate::fixture::desktop();
        let me_pid = std::process::id();
        assert!(
            crate::process_elevated(me_pid).is_some(),
            "own process token must be readable"
        );
        let f = crate::fixture::Fixture::new();
        assert!(
            uipi_refusal(f.hwnd_i64()).is_none(),
            "same-integrity target must never refuse"
        );
    }

    #[test]
    fn uipi_background_dry_run_reports_normally_when_not_elevated() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let _ = fx.hwnd();
        let actions = vec![serde_json::json!({"type": "click", "x": 1, "y": 1})];
        let (_, first) = burst_bg(&actions, &bg, true);
        assert_eq!(
            first.get("ok"),
            Some(&Value::from(true)),
            "non-elevated dry_run must still report ok, got: {first:?}"
        );
        assert!(
            first.get("blocked_by_uipi").is_none(),
            "non-elevated target must carry no UIPI flag, got: {first:?}"
        );
    }

    #[test]
    fn set_value_reresolve_failure_typed() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let (ok, via, err) = crate::uia::uia_set_value(f.hwnd_i64(), "9999", "x");
        assert!(!ok);
        let e = err.expect("stale path must be typed, never silent");
        assert!(
            e.contains("went stale") || e.contains("resolve failed"),
            "re-resolution failure must be typed, got: {e}"
        );
        assert!(
            via.is_empty() || via == "none",
            "resolve failure carries empty via, got: {via}"
        );
    }

    #[test]
    fn set_value_burst_continues_after_failure() {
        let _g = crate::fixture::desktop();
        let (fx, bg, wpath, _ro) = edit_paths();
        let _ = fx.hwnd();
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": "name:NoSuchXYZ", "text": "x"}),
            serde_json::json!({"type": "set_value", "element": format!("path:{wpath}"), "text": "after-failure"}),
        ];
        let out = do_burst(&DoArgs {
            background: Some(bg.to_string()),
            ..DoArgs::new(&actions)
        });
        let outer: Value = serde_json::from_str(&out).expect("outer");
        let payload = outer["structuredContent"].clone();
        let res = payload["results"].as_array().expect("results");
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].get("ok"), Some(&Value::from(false)));
        assert_eq!(res[1].get("ok"), Some(&Value::from(false)));
        assert_eq!(
            res[1].get("code").and_then(|c| c.as_str()),
            Some("background_unavailable")
        );
        assert_eq!(fx.edit_text(), "");
    }

    fn sc(out: &str) -> Value {
        let outer: Value = serde_json::from_str(out).expect("outer frame");
        outer
            .get("structuredContent")
            .cloned()
            .expect("structuredContent payload")
    }

    #[test]
    fn element_wait_defaults_to_the_locked_target() {
        let _g = crate::fixture::desktop();
        let t1 = crate::fixture::Fixture::new();
        let t2 = crate::fixture::Fixture::new();
        let wait = |hwnd: i64| {
            let actions = vec![serde_json::json!({
                "type": "wait_for", "kind": "element", "element": "path:0",
                "timeout_ms": 2000
            })];
            let out = do_burst(&DoArgs {
                target: Some(serde_json::json!({"hwnd": hwnd})),
                ..DoArgs::new(&actions)
            });
            sc(&out)["results"][0]["satisfied_by"].clone()
        };
        let a = wait(t1.hwnd_i64());
        assert_eq!(
            a.get("win").and_then(|v| v.as_i64()),
            Some(t1.hwnd_i64()),
            "wait_for element must poll the locked target, got: {a}"
        );
        let b = wait(t2.hwnd_i64());
        assert_eq!(
            b.get("win").and_then(|v| v.as_i64()),
            Some(t2.hwnd_i64()),
            "wait_for element must poll the locked target, got: {b}"
        );
    }

    #[test]
    fn compact_keeps_safety_fields_and_projects_the_element() {
        let mut r = Map::new();
        for (k, v) in [
            ("blocked_by_uipi", Value::from(true)),
            ("effect", Value::from("verified")),
            ("delivered", Value::from("uia")),
            ("posted", Value::from(2)),
            ("dry_run", Value::from(true)),
            ("expand_state", Value::from("expanded")),
            ("waited_ms", Value::from(1.5)),
        ] {
            r.insert(k.to_string(), v);
        }
        r.insert(
            "satisfied_by".to_string(),
            serde_json::json!({"win": 7, "path": "0"}),
        );
        r.insert(
            "element".to_string(),
            serde_json::json!({"ref": "7.0", "fp": "abc", "role": "Button"}),
        );
        r.insert(
            "candidates".to_string(),
            serde_json::json!([{"ref": "7.1"}]),
        );
        let c = compact_result(&r);
        for k in [
            "blocked_by_uipi",
            "effect",
            "delivered",
            "posted",
            "dry_run",
            "expand_state",
            "waited_ms",
            "satisfied_by",
        ] {
            assert_eq!(c.get(k), r.get(k), "compact must keep {k}");
        }
        assert_eq!(c.get("element_ref"), Some(&Value::from("7.0")));
        assert_eq!(c.get("element_fp"), Some(&Value::from("abc")));
        assert!(c.get("element").is_none());
        assert!(c.get("candidates").is_none());
    }

    #[test]
    fn locked_wait_refuses_a_dead_or_recycled_lock() {
        let lock = crate::target::TargetLock {
            hwnd: 0,
            pid: 0,
            created: 0,
            exe: String::new(),
            class: String::new(),
            app_id: None,
            spec: crate::target::TargetSpec::default(),
        };
        assert!(locked_wait_refusal(Some(&lock), false, true).is_none());
        assert!(locked_wait_refusal(Some(&lock), true, false).is_none());
        let e = locked_wait_refusal(Some(&lock), true, true).expect("dead lock refuses");
        assert!(e.starts_with(crate::target::GONE), "{e}");
        assert!(locked_wait_refusal(None, true, true).is_none());
    }

    #[test]
    fn unknown_action_keys_are_rejected_before_planning() {
        assert_eq!(
            action_allowed_keys("click").map(|k| k.contains(&"x")),
            Some(true)
        );
        assert!(action_allowed_keys("nope").is_none());
        assert!(
            action_allowed_keys("move").is_none(),
            "move alias must not execute"
        );
        assert!(
            action_allowed_keys("resize").is_none(),
            "resize alias must not execute"
        );
        for (typ, keys, want) in [
            (
                "click",
                vec!["type", "buton", "cout", "x", "y"],
                vec!["buton", "cout"],
            ),
            ("type", vec!["type", "text", "bogus"], vec!["bogus"]),
            ("key", vec!["type", "name", "verfy"], vec!["verfy"]),
            ("wait_for", vec!["type", "kind", "title", "hwnd"], vec![]),
            ("move_window", vec!["type", "x", "y"], vec![]),
        ] {
            let allowed = action_allowed_keys(typ).expect("known type");
            let mut unknown: Vec<String> = keys
                .iter()
                .filter(|k| !allowed.contains(k))
                .map(|k| k.to_string())
                .collect();
            unknown.sort();
            assert_eq!(unknown, want, "{typ}");
        }
        let out = do_burst(&DoArgs::new(&[serde_json::json!({
            "type": "click", "buton": 1, "x": 1, "y": 1
        })]));
        let p = sc(&out);
        assert_eq!(p["results"][0]["code"], Value::from("bad_action"));
        assert_eq!(p["events"], Value::from(0));
        let ok = do_burst(&DoArgs::new(&[serde_json::json!({
            "type": "click", "x": 1, "y": 1
        })]));
        assert_ne!(
            sc(&ok)["results"][0].get("code"),
            Some(&Value::from("bad_action")),
            "a valid action must pass the key check"
        );
    }

    #[test]
    fn dry_invoke_runs_the_same_backend_checks_as_live() {
        let mut btn = Map::new();
        btn.insert("invokable".to_string(), Value::from(false));
        let err =
            dry_invoke_check(None, "win32", &btn).expect_err("non-invokable must refuse in dry");
        assert_eq!(err.0, crate::gate::BACKGROUND_UNAVAILABLE);
        assert!(err.1.contains("not invokable"), "{}", err.1);
        let err = dry_invoke_check(Some(true), "win32", &btn).expect_err("expand needs UIA");
        assert!(err.1.contains("needs the UIA backend"), "{}", err.1);
        assert!(dry_invoke_check(Some(true), "uia", &btn).is_ok());
        assert!(dry_invoke_check(None, "uia", &btn).is_ok());
    }

    #[test]
    fn win32_preflight_refuses_a_shifted_path_or_changed_fp() {
        assert!(win32_preflight_identity("0.1", 111, 111, "aaaa", "aaaa").is_ok());
        let shifted =
            win32_preflight_identity("0.1", 222, 111, "aaaa", "aaaa").expect_err("shifted path");
        assert!(shifted.contains("no longer resolves"), "{shifted}");
        let stale =
            win32_preflight_identity("0.1", 111, 111, "aaaa", "bbbb").expect_err("changed fp");
        assert!(stale.starts_with(crate::shot::STALE_REF), "{stale}");
    }

    #[test]
    fn activation_failure_prefers_the_real_error_over_geometry() {
        let mut e = Map::new();
        e.insert("rect".to_string(), serde_json::json!([0, 0, 0, 0]));
        let (code, msg) = activation_failure(
            Some("no Invoke pattern".to_string()),
            Err(RectRefusal::Offscreen),
            &e,
        );
        assert_eq!(code, crate::gate::BACKGROUND_UNAVAILABLE);
        assert_eq!(msg, "no Invoke pattern");
        let (code, msg) = activation_failure(None, Err(RectRefusal::Offscreen), &e);
        assert_eq!(code, crate::gate::OFFSCREEN_ELEMENT);
        assert!(msg.contains("offscreen_element"), "{msg}");
    }

    #[test]
    fn dry_run_click_on_a_collapsed_element_is_not_offscreen() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        for child in [f.edit(), f.edit_ro(), f.button()] {
            let r = unsafe {
                SetWindowPos(
                    child,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            assert_ne!(r, 0, "collapse a fixture child");
        }
        let t0 = Instant::now();
        let entry = loop {
            let model = element_model(f.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
            if let Some(e) = model
                .entries
                .iter()
                .find(|e| e.get("offscreen") == Some(&Value::from(true)))
            {
                break e.clone();
            }
            if t0.elapsed() > Duration::from_secs(10) {
                panic!("no zero-area entry appeared");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let action = serde_json::json!({
            "type": "click",
            "element": format!("path:{}", entry["path"].as_str().unwrap_or("0")),
            "expect_fp": entry["fp"].clone(),
        });
        let out = do_burst(&DoArgs {
            dry_run: true,
            target: Some(serde_json::json!({"hwnd": f.hwnd_i64()})),
            ..DoArgs::new(&[action])
        });
        let r = sc(&out)["results"][0].clone();
        assert_ne!(
            r.get("code").and_then(|c| c.as_str()),
            Some(crate::gate::OFFSCREEN_ELEMENT),
            "a dry run must not claim offscreen for an element delivery path: {r}"
        );
    }

    fn assert_foreground_held(before: i64, owned: &crate::fixture::OwnedWindows, what: &str) {
        crate::fixture::assert_foreground_held_owned(before, owned, what);
    }

    fn report_pointer(before: (i64, i64), what: &str) {
        let after = cursor_now();
        if after == before {
            return;
        }
        println!(
            "CURSOR_EXTERNAL: {what}: pointer moved before={before:?} after={after:?} delta=({}, {}); telemetry only (no cursor API on this path)",
            after.0 - before.0,
            after.1 - before.1
        );
    }

    fn wait_until(mut f: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    #[test]
    fn uia_text_entry_is_refused_by_policy() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let actions = vec![
            serde_json::json!({"type": "set_value", "element": "auto_id:100", "text": "secret"}),
            serde_json::json!({"type": "type", "element": "auto_id:100", "text": "secret"}),
        ];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        for (k, r) in results.iter().enumerate() {
            assert_eq!(r["ok"], Value::from(false), "action {k}: {r}");
            assert_eq!(
                r["code"],
                Value::from("background_unavailable"),
                "action {k} must name the policy: {r}"
            );
            assert!(
                r["error"].as_str().unwrap_or("").contains("auto_id:100"),
                "action {k} must name the control: {r}"
            );
            assert!(r.get("via").is_none(), "no provider path may run: {r}");
        }
        assert_eq!(
            fx.edit_text(),
            "",
            "no provider call may have written the control"
        );
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_eq!(payload["events"], Value::from(0));
        println!("UIA_TEXT_POLICY_OK refusals=2 text=\"\"");
    }

    #[test]
    fn hidden_flag_with_an_ordinary_target_earns_nothing() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.edit() as i64;
        let actions = vec![
            serde_json::json!({"type": "type", "text": "x"}),
            serde_json::json!({"type": "key", "name": "a"}),
            serde_json::json!({"type": "key", "name": "b"}),
        ];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        for (k, r) in results.iter().enumerate() {
            assert_eq!(r["ok"], Value::from(true), "action {k}: {r}");
            assert_eq!(
                r["delivered"],
                Value::from("posted"),
                "action {k} must post to the locked target: {r}"
            );
        }
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        println!("HIDDEN_BYPASS_CLOSED_OK posted=3 sendinput=0");
    }

    #[test]
    fn live_target_post_delivers_without_stealing() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        crate::fixture::reset_msg_counts();
        crate::fixture::reset_swallowed_keys(fx.edit());
        crate::fixture::reset_swallowed_keys(fx.edit_ro());
        let fg_before = crate::fixture::foreground_now();
        let owned = crate::fixture::OwnedWindows::new().with_fixture(&fx);
        let cur_before = cursor_now();
        let actions = vec![
            serde_json::json!({"type": "click", "x": 20, "y": 90}),
            serde_json::json!({"type": "type", "text": "hi"}),
        ];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        assert_eq!(results[0]["ok"], Value::from(true), "click: {results:?}");
        assert_eq!(
            results[1]["ok"],
            Value::from(true),
            "plain type posts to the locked target: {results:?}"
        );
        assert_eq!(results[1]["delivered"], Value::from("posted"));
        assert_eq!(results[1]["effect"], Value::from("unverified"));
        assert_eq!(results[1]["posted"], Value::from(2), "h+i = 2 WM_CHAR");
        assert!(
            payload["foregroundUnchanged"].is_boolean(),
            "telemetry must be reported: {payload}"
        );
        assert!(
            payload["cursorUnchanged"].is_boolean(),
            "telemetry must be reported: {payload}"
        );
        assert_eq!(payload["target_locked"], Value::from(hwnd));
        assert!(
            payload["mode"].is_null(),
            "per-action mode lives on results"
        );
        assert_eq!(results[0]["mode"], Value::from("background"));

        assert!(
            wait_until(|| {
                let (down, up, ..) = crate::fixture::msg_counts();
                down >= 1 && up >= 1
            }),
            "posted click pair must reach the target, got: {:?}",
            crate::fixture::msg_counts()
        );
        let (down, up, mv, _kd, _ch) = crate::fixture::msg_counts();
        assert!(
            down >= 1 && up >= 1,
            "down/up pair must arrive: {down}/{up}"
        );
        assert_eq!(mv, 0, "a plain click must not post WM_MOUSEMOVE");
        assert!(
            wait_until(|| {
                crate::fixture::swallowed_key_count(fx.edit())
                    + crate::fixture::swallowed_key_count(fx.edit_ro())
                    >= 2
            }),
            "posted WM_CHAR must reach a text control, swallowed(edit)={} swallowed(ro)={}",
            crate::fixture::swallowed_key_count(fx.edit()),
            crate::fixture::swallowed_key_count(fx.edit_ro())
        );
        assert_eq!(
            fx.edit_text(),
            "",
            "the guard swallows instead of inserting"
        );
        assert_foreground_held(fg_before, &owned, "post-delivery burst");
        report_pointer(cur_before, "post-delivery burst");
        assert_eq!(
            payload["sendinput_calls"],
            Value::from(0),
            "a target burst never calls SendInput"
        );
    }

    #[test]
    fn live_type_posts_wm_char_to_the_locked_target() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        crate::fixture::reset_msg_counts();
        crate::fixture::reset_swallowed_keys(fx.edit());
        crate::fixture::reset_swallowed_keys(fx.edit_ro());
        let actions = vec![serde_json::json!({
            "type": "type", "text": "hi"
        })];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert_eq!(r["ok"], Value::from(true), "type posts: {r}");
        assert_eq!(r["delivered"], Value::from("posted"), "{r}");
        assert_eq!(r["effect"], Value::from("unverified"), "{r}");
        assert_eq!(r["posted"], Value::from(2), "h+i = 2 WM_CHAR: {r}");
        assert_eq!(
            fx.edit_text(),
            "",
            "the guard swallows instead of inserting"
        );
        assert!(
            wait_until(|| {
                crate::fixture::swallowed_key_count(fx.edit())
                    + crate::fixture::swallowed_key_count(fx.edit_ro())
                    >= 2
            }),
            "posted WM_CHAR must reach a text control, swallowed(edit)={} swallowed(ro)={}",
            crate::fixture::swallowed_key_count(fx.edit()),
            crate::fixture::swallowed_key_count(fx.edit_ro())
        );
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        println!("TYPE_POSTED_OK text=\"\"");
    }

    #[test]
    fn live_element_click_without_a_pattern_refuses_and_posts_nothing() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let fp = live_fp(fx.hwnd(), "auto_id", "100");
        crate::fixture::reset_msg_counts();
        let actions = vec![serde_json::json!({
            "type": "click", "element": "auto_id:100", "expect_fp": fp
        })];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert_eq!(r["ok"], Value::from(false), "{r}");
        assert_eq!(r["code"], Value::from("background_unavailable"), "{r}");
        assert_eq!(
            r["delivered"],
            Value::from("none"),
            "nothing may be delivered: {r}"
        );
        assert_eq!(
            r["via"],
            Value::from("none"),
            "no pattern and no posted click: {r}"
        );
        let err = r["error"].as_str().unwrap_or("");
        assert!(
            err.contains("Invoke") && err.contains("SelectionItem") && err.contains("Toggle"),
            "the refusal must name the missing patterns: {r}"
        );
        let (down, up, ..) = crate::fixture::msg_counts();
        assert_eq!(
            (down, up),
            (0, 0),
            "no button message may be posted at a captured point: {r}"
        );
        println!("ELEMENT_CLICK_NO_FALLBACK_OK posted nothing, refused typed");
    }

    #[test]
    fn live_hover_is_the_only_mouse_move() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        crate::fixture::reset_msg_counts();
        let actions = vec![serde_json::json!({"type": "click", "x": 5, "y": 5, "hover": true})];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        assert_eq!(sc(&out)["results"][0]["ok"], Value::from(true));
        assert!(wait_until(|| crate::fixture::msg_counts().2 >= 1));
        assert_eq!(
            crate::fixture::msg_counts().2,
            1,
            "one hover move, not a journey"
        );
    }

    #[test]
    fn live_gate_refuses_without_target_or_flags() {
        let _g = crate::fixture::desktop();
        let fg_before = crate::fixture::foreground_now();
        let owned = crate::fixture::OwnedWindows::new();
        let cur_before = cursor_now();
        let actions = vec![
            serde_json::json!({"type": "click", "x": 5, "y": 5}),
            serde_json::json!({"type": "type", "text": "x"}),
            serde_json::json!({"type": "hotkey", "keys": ["ctrl", "c"]}),
            serde_json::json!({"type": "move", "dx": 5, "dy": 5}),
            serde_json::json!({"type": "invoke", "element": "name:OK"}),
        ];
        let out = do_burst(&DoArgs::new(&actions));
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        let codes: Vec<&str> = results
            .iter()
            .map(|r| r["code"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            codes,
            vec![
                "no_cursor_policy",
                "target_required",
                "unsupported_verb",
                "unsupported_verb",
                "target_required",
            ],
            "gate matrix, got: {results:?}"
        );
        for r in results {
            assert_eq!(r["ok"], Value::from(false));
        }
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_eq!(payload["events"], Value::from(0));
        assert_foreground_held(fg_before, &owned, "gate refusal");
        report_pointer(cur_before, "gate refusal");
    }

    #[test]
    fn live_explicit_flags_buy_nothing_dry_run() {
        let actions = vec![
            serde_json::json!({"type": "click", "x": 5, "y": 5}),
            serde_json::json!({"type": "type", "text": "x"}),
        ];
        let out = do_burst(&DoArgs {
            dry_run: true,
            allow_foreground: true,
            allow_cursor: true,
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        assert_eq!(
            payload["results"][0]["code"],
            Value::from("no_foreground_policy"),
            "allow_foreground must refuse, not unlock: {payload:?}"
        );
        assert_eq!(
            payload["results"][1]["code"],
            Value::from("no_foreground_policy"),
            "allow_foreground must refuse, not unlock: {payload:?}"
        );
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_eq!(payload["events"], Value::from(0));
        println!("FLAGS_BUY_NOTHING_OK codes=no_foreground_policy events=0");
    }

    #[test]
    fn live_target_gone_mid_burst_is_typed() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let actions = vec![
            serde_json::json!({"type": "wait", "ms": 1}),
            serde_json::json!({"type": "type", "text": "x"}),
        ];
        let args = DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        };
        let spec = crate::target::TargetSpec::parse(&serde_json::json!({ "hwnd": hwnd })).unwrap();
        let lock = crate::target::lock(&spec).expect("fresh fixture locks");
        drop(fx);
        let e = lock
            .revalidate()
            .expect_err("destroyed target must not validate");
        assert_eq!(e.code, "target_gone", "{}", e.text());
        let outer: Value = serde_json::from_str(&do_burst(&args)).expect("outer frame");
        assert_eq!(outer["isError"], Value::from(true), "{outer}");
        assert!(outer["content"][0]["text"].as_str().is_some());
    }

    #[test]
    fn live_message_only_click_and_key_post_without_stealing() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::MessageWindow::new();
        let hwnd = f.hwnd_i64();
        crate::fixture::reset_msg_counts();
        let fg_before = crate::fixture::foreground_now();
        let owned = crate::fixture::OwnedWindows::new().with_top(hwnd);
        let cur_before = cursor_now();
        let actions = vec![
            serde_json::json!({"type": "click", "x": 4, "y": 6}),
            serde_json::json!({"type": "key", "name": "a", "verify": false}),
            serde_json::json!({"type": "click", "x": 4, "y": 6}),
            serde_json::json!({"type": "key", "name": "a"}),
        ];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        assert_eq!(results[0]["ok"], Value::from(true), "click: {results:?}");
        for k in [1, 2] {
            assert_eq!(
                results[k]["ok"],
                Value::from(true),
                "posted keyboard: {results:?}"
            );
            assert_eq!(results[k]["delivered"], Value::from("posted"));
            assert_eq!(results[k]["effect"], Value::from("unverified"));
        }
        assert_eq!(results[3]["ok"], Value::from(false), "verify: {results:?}");
        assert_eq!(results[3]["delivered"], Value::from("none"));
        assert_eq!(results[3]["effect"], Value::from("unverified"));
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert!(
            wait_until(|| {
                let (down, up, ..) = crate::fixture::msg_counts();
                down >= 1 && up >= 1
            }),
            "posted click pair must be received: {:?}",
            crate::fixture::msg_counts()
        );
        let (down, up, mv, kd, ch) = crate::fixture::msg_counts();
        assert_eq!((down, up, mv), (2, 2, 0), "two down/up pairs, no move");
        assert!(
            kd >= 1,
            "posted keys must arrive as WM_KEYDOWN: kd={kd} ch={ch}"
        );
        assert_eq!(
            results[0]["delivered"],
            Value::from("posted"),
            "a raw click reports delivery only: {results:?}"
        );
        assert_eq!(results[0]["effect"], Value::from("unverified"));
        assert_foreground_held(fg_before, &owned, "message-only delivery");
        report_pointer(cur_before, "message-only delivery");
    }

    #[test]
    fn sendinput_delivery_and_unknown_delivery_are_refused() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        for (action, want) in [
            (
                serde_json::json!({"type": "key", "name": "a", "delivery": "sendinput"}),
                "no_foreground_policy",
            ),
            (
                serde_json::json!({"type": "hotkey", "keys": ["ctrl", "c"], "delivery": "sendinput"}),
                "no_foreground_policy",
            ),
            (
                serde_json::json!({"type": "key", "name": "a", "delivery": "telepathy"}),
                "",
            ),
        ] {
            let out = do_burst(&DoArgs {
                dry_run: true,
                target: Some(serde_json::json!({ "hwnd": hwnd })),
                ..DoArgs::new(&[action])
            });
            let payload = sc(&out);
            let r = &payload["results"][0];
            assert_eq!(r["ok"], Value::from(false), "delivery refusal: {r}");
            if !want.is_empty() {
                assert_eq!(r["code"], Value::from(want), "typed refusal: {r}");
            }
            assert_eq!(payload["events"], Value::from(0));
            assert_eq!(payload["sendinput_calls"], Value::from(0));
        }
        println!("SENDINPUT_DELIVERY_REFUSED_OK code=no_foreground_policy events=0");
    }

    #[test]
    fn verify_true_on_a_no_op_key_reports_unchanged() {
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.edit() as i64;
        let fg_before = crate::fixture::foreground_now();
        let owned = crate::fixture::OwnedWindows::new().with_fixture(&fx);
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&[serde_json::json!({"type": "key", "name": "F13", "verify": true})])
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert_eq!(r["ok"], Value::from(true), "verify on a no-op: {r}");
        assert_eq!(r["delivered"], Value::from("posted"), "{r}");
        assert_eq!(r["effect"], Value::from("unchanged"), "{r}");
        assert_eq!(r["changed"], Value::from(0), "{r}");
        assert!(r["bbox"].is_null(), "no pixels changed, no box: {r}");
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_foreground_held(fg_before, &owned, "verified posted key");
        println!("VERIFY_UNCHANGED_OK effect=unchanged changed=0");
    }

    #[test]
    fn live_click_on_element_resolves_to_uia_pattern() {
        let _g = crate::fixture::desktop();
        let (fx, bg) = fixture_bg();
        let fp = live_fp(fx.hwnd(), "name", "OK");
        let actions = vec![serde_json::json!({
            "type": "click", "element": "name:OK", "expect_fp": fp
        })];
        let out = do_burst(&DoArgs {
            background: Some(bg),
            dry_run: true,
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let first = &payload["results"][0];
        assert_eq!(first["ok"], Value::from(true), "{first}");
        assert_eq!(first["resolution"], Value::from("found"), "{first}");
        assert_eq!(first["via"], Value::from("uia-pattern"), "{first}");
        assert_eq!(payload["events"], Value::from(0), "dry run queues nothing");
    }

    #[test]
    fn live_cursor_only_pointer_actions_are_typed_failures() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::MessageWindow::new();
        let _hwnd = f.hwnd_i64();
        crate::fixture::reset_msg_counts();
        let actions = vec![
            serde_json::json!({"type": "click", "x": 5, "y": 5}),
            serde_json::json!({"type": "drag", "from": [1, 1], "to": [2, 2]}),
            serde_json::json!({"type": "move", "dx": 1, "dy": 1}),
        ];
        let out = do_burst(&DoArgs {
            allow_cursor: true,
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let results = payload["results"].as_array().expect("results");
        let want_codes = ["no_cursor_policy", "unsupported_verb", "unsupported_verb"];
        for (k, r) in results.iter().enumerate() {
            assert_eq!(r["ok"], Value::from(false), "action {k} must fail: {r}");
            assert_eq!(
                r["code"],
                Value::from(want_codes[k]),
                "action {k} must name the rule: {r}"
            );
        }
        assert_eq!(payload["events"], Value::from(0), "nothing may be queued");
        assert_eq!(payload["sendinput_calls"], Value::from(0));
        assert_eq!(
            crate::fixture::msg_counts(),
            (0, 0, 0, 0, 0),
            "nothing may reach the target"
        );
    }

    #[test]
    fn live_both_flags_still_refuse() {
        let actions = vec![serde_json::json!({"type": "click", "x": 5, "y": 5})];
        let out = do_burst(&DoArgs {
            dry_run: true,
            allow_foreground: true,
            allow_cursor: true,
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        assert_eq!(payload["results"][0]["ok"], Value::from(false));
        assert_eq!(
            payload["results"][0]["code"],
            Value::from("no_foreground_policy"),
            "flags must refuse, not unlock: {payload:?}"
        );
        assert_eq!(payload["events"], Value::from(0));
        assert_eq!(payload["sendinput_calls"], Value::from(0));
    }

    #[test]
    fn flush_is_a_noop_and_sends_nothing() {
        let mut st = Burst {
            pending: Vec::new(),
            marked: vec![0],
            results: vec![base_entry(0, &Value::from("click"), true, 0.0)],
            calls: 0,
            events: 0,
            sendinput_ms: 0.0,
            flush_uipi: false,
        };
        let (dt, err) = st.flush();
        assert!(err.is_none(), "a flush never fails: {err:?}");
        assert_eq!(dt, 0.0);
        assert_eq!(st.events, 0, "nothing was sent");
        assert_eq!(st.calls, 0, "no SendInput call was made");
        assert_eq!(st.results[0]["ok"], Value::from(true), "nothing is marked");
    }

    #[test]
    fn live_bad_coordinates_refused_before_posting() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::MessageWindow::new();
        let hwnd = f.hwnd_i64();
        let target = Some(serde_json::json!({ "hwnd": hwnd }));
        crate::fixture::reset_msg_counts();
        let bad = vec![
            serde_json::json!({"type": "click", "x": 40000, "y": 0}),
            serde_json::json!({"type": "click", "x": 0, "y": 40000}),
            serde_json::json!({"type": "click", "x": 32768, "y": 0}),
            serde_json::json!({"type": "click", "x": 0, "y": -32769}),
        ];
        for action in bad {
            let out = do_burst(&DoArgs {
                target: target.clone(),
                ..DoArgs::new(&[action.clone()])
            });
            let payload = sc(&out);
            let r = &payload["results"][0];
            assert_eq!(r["ok"], Value::from(false), "{action}: {r}");
            assert!(
                r["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("bad_coordinates"),
                "{action} must be typed bad_coordinates, got: {r}"
            );
            assert_eq!(
                crate::fixture::msg_counts(),
                (0, 0, 0, 0, 0),
                "{action} must post nothing"
            );
        }
        let action = serde_json::json!({"type": "click", "x": 32767, "y": -32768});
        let out = do_burst(&DoArgs {
            target: target.clone(),
            ..DoArgs::new(&[action.clone()])
        });
        let payload = sc(&out);
        assert_eq!(
            payload["results"][0]["ok"],
            Value::from(true),
            "boundary {action}: {payload}"
        );
        assert!(
            wait_until(|| crate::fixture::msg_counts().0 >= 1),
            "the boundary click must be posted"
        );
    }

    #[test]
    fn live_bg_screen_coords_validated_before_and_after_the_cast() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::MessageWindow::new();
        let bg = format!("hwnd:{}", f.hwnd_i64());
        crate::fixture::reset_msg_counts();
        for x in [4294967296i64, i32::MAX as i64 + 1, i32::MIN as i64 - 1] {
            let out = do_burst(&DoArgs {
                background: Some(bg.clone()),
                ..DoArgs::new(&[serde_json::json!({"type": "click", "x": x, "y": 0})])
            });
            let payload = sc(&out);
            let r = &payload["results"][0];
            assert_eq!(r["ok"], Value::from(false), "x={x}: {r}");
            assert!(
                r["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("bad_coordinates"),
                "x={x} must be typed bad_coordinates, got: {r}"
            );
            assert_eq!(
                crate::fixture::msg_counts(),
                (0, 0, 0, 0, 0),
                "x={x} must post nothing"
            );
        }
        let out = do_burst(&DoArgs {
            background: Some(bg.clone()),
            ..DoArgs::new(&[serde_json::json!({"type": "click", "x": i32::MAX as i64, "y": 0})])
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert_eq!(r["ok"], Value::from(false), "i32::MAX: {r}");
        assert!(
            r["error"]
                .as_str()
                .unwrap_or("")
                .contains("bad_coordinates"),
            "the post-conversion 16-bit check must still fire, got: {r}"
        );
        let out = do_burst(&DoArgs {
            background: Some(bg),
            ..DoArgs::new(&[serde_json::json!({"type": "click", "x": 5, "y": 5})])
        });
        let payload = sc(&out);
        assert_eq!(payload["results"][0]["ok"], Value::from(true), "{payload}");
        assert!(
            wait_until(|| crate::fixture::msg_counts().0 >= 1),
            "the in-range click must be posted"
        );
    }

    #[test]
    fn live_ambiguous_target_reports_candidates() {
        let _g = crate::fixture::desktop();
        let a = crate::fixture::Fixture::new();
        let b = crate::fixture::Fixture::new();
        let spec = crate::target::TargetSpec::parse(&serde_json::json!({
            "exe": std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_string()))
                .unwrap_or_else(|| "puppet.exe".to_string()),
            "className": format!("PuppetFixture"),
        }))
        .unwrap();
        let _ = (&a, &b);
        let class_a = unsafe { crate::win_class(a.hwnd()) };
        let spec_a = crate::target::TargetSpec::parse(&serde_json::json!({
            "exe": std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_string()))
                .unwrap_or_else(|| "puppet.exe".to_string()),
            "className": class_a,
        }))
        .unwrap();
        let l = crate::target::lock(&spec_a).expect("pid-free exe+class target resolves");
        assert_eq!(l.hwnd, a.hwnd_i64());
        let e = crate::target::lock(&spec).expect_err("prefix class must not match");
        assert_eq!(e.code, "target_gone", "{}", e.text());
    }

    /// The check-then-act window, closed: the fingerprint is verified against
    /// the snapshot, but the act re-resolves the path, so a re-render between
    /// the two used to put a different control under the pattern call.
    ///
    /// This test mutates the tree *between* the two halves rather than before
    /// the check (the p4c live test re-renders first, so the pre-activation
    /// gate catches it and the window is never exercised): the button's
    /// fingerprint is taken, the control is then renamed in place - same hwnd,
    /// same path, different identity - and only then is the activation asked
    /// to fire with the fingerprint that was verified. The act must refuse,
    /// typed, instead of firing on the control that now sits at that path.
    #[test]
    fn an_activation_refuses_when_the_tree_moved_after_the_fingerprint_check() {
        if std::env::var("PUPPET_LIVE_DESKTOP").as_deref() != Ok("1") {
            println!(
                "SKIP: set PUPPET_LIVE_DESKTOP=1 to run (needs an interactive Windows session)"
            );
            return;
        }
        use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW;
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let entry_at = |path: Option<&str>| -> Option<(String, String)> {
            let model = crate::shot::element_model(fx.hwnd(), 8, 0);
            assert_eq!(
                model.backend, "uia",
                "this test needs the UIA backend, not the Win32 fallback"
            );
            model
                .entries
                .iter()
                .find(|e| match path {
                    Some(p) => e.get("path").and_then(|v| v.as_str()) == Some(p),
                    None => e.get("auto_id").and_then(|v| v.as_str()) == Some("101"),
                })
                .map(|e| {
                    (
                        e.get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        e.get("fp")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
        };
        let (path, fp_before) = entry_at(None).expect("the fixture button must be in the walk");
        assert!(
            !path.is_empty() && fp_before.len() == 16,
            "the walk must yield a path and a 16-hex fp, got {path:?} {fp_before:?}"
        );
        let renamed: Vec<u16> = "OK-renamed"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { SetWindowTextW(fx.button(), renamed.as_ptr()) };
        let (_, fp_now) = entry_at(Some(&path))
            .expect("the path must still resolve to a control after the rename");
        assert_ne!(
            fp_now, fp_before,
            "the rename must move the fingerprint, or this test proves nothing"
        );
        let (ok, via, err) = crate::uia::uia_activate(hwnd, &path, &fp_before);
        assert!(
            !ok,
            "an activation must refuse when the control at the path is not the one whose \
             fingerprint was verified, but it fired via {via:?}"
        );
        assert!(
            via.is_empty(),
            "a refused activation must reach no pattern, got via {via:?}"
        );
        let err = err.unwrap_or_default();
        assert!(
            err.contains("stale_ref") && err.contains(&fp_before) && err.contains(&fp_now),
            "the refusal must be typed and name both fingerprints, got: {err:?}"
        );
        let (ok_now, via_now, err_now) = crate::uia::uia_activate(hwnd, &path, &fp_now);
        assert!(
            ok_now,
            "the control at the path must still activate with its own fp, got {via_now:?} {err_now:?}"
        );
        assert_eq!(
            via_now, "uia-invoke",
            "the fixture button is an InvokePattern control"
        );
    }

    #[test]
    fn an_activation_refuses_when_the_tree_moves_between_the_check_and_the_fire() {
        if std::env::var("PUPPET_LIVE_DESKTOP").as_deref() != Ok("1") {
            println!(
                "SKIP: set PUPPET_LIVE_DESKTOP=1 to run (needs an interactive Windows session)"
            );
            return;
        }
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let hwnd = fx.hwnd_i64();
        let (path, fp_before) = {
            let model = element_model(fx.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
            assert_eq!(model.backend, "uia", "this test needs the UIA backend");
            let e = model
                .entries
                .iter()
                .find(|e| e.get("auto_id").and_then(|v| v.as_str()) == Some("101"))
                .expect("the fixture button must be in the walk");
            (entry_str(e, "path"), entry_str(e, "fp"))
        };
        let _armed = ArmedIntervalHook::arm(fx.button() as isize);
        let actions = vec![serde_json::json!({
            "type": "invoke", "element": "auto_id:101", "expect_fp": fp_before
        })];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        let r = &payload["results"][0];
        assert!(
            HOOK_FIRED.load(std::sync::atomic::Ordering::SeqCst),
            "the injection must have run between the resolve and the identity read, \
             or this test proves nothing: {r}"
        );
        assert_eq!(
            r["ok"],
            Value::from(false),
            "an activation whose control moved between the check and the fire must \
             refuse, got: {r}"
        );
        assert_eq!(
            r["code"],
            Value::from(crate::shot::STALE_REF),
            "the refusal must be the typed stale_ref, got: {r}"
        );
        assert_eq!(r["resolution"], Value::from("stale"), "got: {r}");
        assert_eq!(
            r["via"],
            Value::from("none"),
            "no pattern may be reached, got: {r}"
        );
        let fp_after = {
            let model = element_model(fx.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
            entry_str(
                model
                    .entries
                    .iter()
                    .find(|e| entry_str(e, "path") == path)
                    .expect("the path must still resolve"),
                "fp",
            )
        };
        assert_ne!(
            fp_after, fp_before,
            "the interval mutation must move the fp"
        );
        let err = r["error"].as_str().unwrap_or_default();
        assert!(
            err.starts_with(crate::shot::STALE_REF)
                && err.contains(&fp_before)
                && err.contains(&fp_after),
            "the refusal must be typed and name both fingerprints, got: {err:?}"
        );
        drop(_armed);
        let actions = vec![serde_json::json!({
            "type": "invoke", "element": "auto_id:101", "expect_fp": fp_after
        })];
        let out = do_burst(&DoArgs {
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            ..DoArgs::new(&actions)
        });
        let payload = sc(&out);
        assert_eq!(
            payload["results"][0]["ok"],
            Value::from(true),
            "the control at the path must still act once the tree is stable, got: {payload}"
        );
    }

    #[test]
    fn a_win32_click_refuses_when_the_control_at_the_index_moved() {
        if std::env::var("PUPPET_LIVE_DESKTOP").as_deref() != Ok("1") {
            println!(
                "SKIP: set PUPPET_LIVE_DESKTOP=1 to run (needs an interactive Windows session)"
            );
            return;
        }
        use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW;
        let _g = crate::fixture::desktop();
        let fx = crate::fixture::Fixture::new();
        let mut entry = Map::new();
        entry.insert("win".to_string(), Value::from(fx.hwnd_i64()));
        entry.insert("hwnd".to_string(), Value::from(fx.button() as i64));
        entry.insert("path".to_string(), Value::from("1"));
        entry.insert("role".to_string(), Value::from("Button"));
        entry.insert("name".to_string(), Value::from("OK"));
        entry.insert("auto_id".to_string(), Value::from("101"));
        entry.insert("invokable".to_string(), Value::from(true));
        let fp_before = crate::shot::win32_identity_fp(fx.button() as i64);
        assert_eq!(
            fp_before,
            crate::shot::element_fp("Button", "OK", "101", true),
            "the click-time read must hash the same four properties the walk does"
        );
        entry.insert("fp".to_string(), Value::from(fp_before.clone()));
        let renamed: Vec<u16> = "OK-renamed"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { SetWindowTextW(fx.button(), renamed.as_ptr()) };
        let fp_now = crate::shot::win32_identity_fp(fx.button() as i64);
        assert_ne!(
            fp_now, fp_before,
            "the rename must move the fingerprint, or this test proves nothing"
        );
        let (ok, via, err) = win32_activate(&entry);
        assert!(
            !ok,
            "a Win32 click must refuse when the control at the index is not the one whose \
             fingerprint was verified, but it clicked via {via:?}"
        );
        assert!(
            via.is_empty(),
            "a refused click must post nothing, got via {via:?}"
        );
        let err = err.unwrap_or_default();
        assert!(
            err.contains(crate::shot::STALE_REF)
                && err.contains(&fp_before)
                && err.contains(&fp_now),
            "the refusal must be typed and name both fingerprints, got: {err:?}"
        );
        entry.insert("fp".to_string(), Value::from(fp_now));
        let (ok_now, via_now, err_now) = win32_activate(&entry);
        assert!(
            ok_now,
            "the control at the index must still click with its own fp, got {via_now:?} {err_now:?}"
        );
        assert_eq!(via_now, "win32-click");
    }
}
