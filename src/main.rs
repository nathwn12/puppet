#![windows_subsystem = "windows"]

mod schemas;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, FILETIME, HANDLE, HWND, LPARAM, RECT,
};
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const MODE_B_NOTE: &str = "Mode B (Windows.Graphics.Capture) deferred: needs a WinRT + D3D11 frame pool in this Rust stack and is untestable on a single-monitor box here; Mode A covers the verifiable cases.";
const FORMULA: &str = "screen_x = source.x + round((img_x + 0.5) * source.w / image.w); screen_y = source.y + round((img_y + 0.5) * source.h / image.h)";
const SUPPORTED_VERSIONS: [&str; 2] = ["2025-06-18", "2025-11-25"];
const LATEST_VERSION: &str = "2025-11-25";
const MODERN_VERSION: &str = "2026-07-28";
const ALL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-11-25", "2026-07-28"];
const ELEMENT_CAP: usize = 200;
const UIA_DEPTH_LIMIT: i64 = 8;
const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;

type StaleMap = HashMap<i64, (String, (i32, i32, i32, i32), u64)>;

static STALE: LazyLock<Mutex<StaleMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub fn forget_stale(hwnd: i64) {
    STALE.lock().unwrap().remove(&hwnd);
}

// stderr-only logger (stdout = JSON-RPC alone); level via PUPPET_LOG_LEVEL, default warn; write errors ignored (never panic a worker).
pub(crate) mod log {
    use std::fmt::Arguments;
    use std::io::Write;
    use std::sync::LazyLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Clone, Copy)]
    enum Level {
        Off,
        Error,
        Warn,
        Info,
        Debug,
    }

    impl Level {
        fn rank(self) -> u8 {
            match self {
                Level::Off => 0,
                Level::Error => 1,
                Level::Warn => 2,
                Level::Info => 3,
                Level::Debug => 4,
            }
        }

        fn as_str(self) -> &'static str {
            match self {
                Level::Off => "OFF",
                Level::Error => "ERROR",
                Level::Warn => "WARN",
                Level::Info => "INFO",
                Level::Debug => "DEBUG",
            }
        }
    }

    static MAX: LazyLock<Level> = LazyLock::new(|| match std::env::var("PUPPET_LOG_LEVEL") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "off" => Level::Off,
            "error" => Level::Error,
            "info" => Level::Info,
            "debug" => Level::Debug,
            _ => Level::Warn,
        },
        Err(_) => Level::Warn,
    });

    pub(crate) fn warn(target: &str, args: Arguments<'_>) {
        emit(Level::Warn, target, args);
    }

    fn emit(level: Level, target: &str, args: Arguments<'_>) {
        if level.rank() > MAX.rank() {
            return;
        }
        let message = args.to_string().replace(['\n', '\r'], " ");
        let line = format!("{} {} {target} {message}\n", stamp(), level.as_str());
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(line.as_bytes());
        let _ = stderr.flush();
    }

    fn stamp() -> String {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = elapsed.as_secs() as i64;
        let days = secs.div_euclid(86_400);
        let tod = secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            tod / 3_600,
            (tod % 3_600) / 60,
            tod % 60,
            elapsed.subsec_millis()
        )
    }

    fn civil_from_days(days_in: i64) -> (i64, i64, i64) {
        let days = days_in + 719_468;
        let era = days.div_euclid(146_097);
        let doe = days.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let year = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        (if month <= 2 { year + 1 } else { year }, month, day)
    }
}

fn py_round_half_even(x: f64) -> f64 {
    if !x.is_finite() || x.abs() > 9.0e15 {
        return x;
    }
    let f = x.floor();
    let d = x - f;
    if d < 0.5 {
        f
    } else if d > 0.5 {
        f + 1.0
    } else if (f as i64) % 2 == 0 {
        f
    } else {
        f + 1.0
    }
}

fn py_round_n(x: f64, n: u32) -> f64 {
    let m = 10f64.powi(n as i32);
    py_round_half_even(x * m) / m
}

fn py_repr_str(s: &str) -> String {
    let needs_double = s.contains('\'') && !s.contains('"');
    let q = if needs_double { '"' } else { '\'' };
    let mut o = String::with_capacity(s.len() + 2);
    o.push(q);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\'' if q == '\'' => o.push_str("\\'"),
            '"' if q == '"' => o.push_str("\\\""),
            c => o.push(c),
        }
    }
    o.push(q);
    o
}

struct VErr {
    loc: String,
    msg: String,
    typ: String,
    iv: String,
    it: String,
}

fn input_type_of(v: &Value) -> &'static str {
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

const IV_STR_PREFIX_CHARS: usize = 24;
const IV_RENDER_MAX_CHARS: usize = 96;

fn cap_rendered(s: String) -> String {
    let n = s.chars().count();
    if n <= IV_RENDER_MAX_CHARS {
        return s;
    }
    let prefix: String = s.chars().take(IV_RENDER_MAX_CHARS).collect();
    format!("{prefix}…({n} chars)")
}

fn render_iv(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let n = s.chars().count();
            if n <= IV_STR_PREFIX_CHARS {
                py_repr_str(s)
            } else {
                let prefix: String = s.chars().take(IV_STR_PREFIX_CHARS).collect();
                format!("{}…({n} chars)", py_repr_str(&prefix))
            }
        }
        Value::Array(_) | Value::Object(_) => cap_rendered(py_repr_value(v)),
    }
}

fn verr_text(tool: &str, errs: &[VErr]) -> String {
    let mut s = if errs.len() == 1 {
        format!("1 validation error for call[{tool}]")
    } else {
        format!("{} validation errors for call[{tool}]", errs.len())
    };
    for e in errs {
        s.push_str(&format!(
            "\n{}\n  {} [type={}, input_value={}, input_type={}]\n    For further information visit https://errors.pydantic.dev/2.14/v/{}",
            e.loc, e.msg, e.typ, e.iv, e.it, e.typ
        ));
    }
    s
}

pub(crate) fn int_overflow_err(v: &Value) -> String {
    let rendered = match v {
        Value::String(s) => py_repr_str(s),
        other => other.to_string(),
    };
    format!(
        "integer out of range: {} does not fit in i64",
        cap_rendered(rendered)
    )
}

pub(crate) fn is_int_overflow(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            if n.as_i64().is_some() {
                false
            } else if let Some(u) = n.as_u64() {
                u > i64::MAX as u64
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() || f.fract() != 0.0 {
                    false
                } else {
                    const MAX_F: f64 = 9223372036854775808.0;
                    const MIN_F: f64 = -9223372036854775808.0;
                    !(MIN_F..MAX_F).contains(&f)
                }
            } else {
                false
            }
        }
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            let t = t.as_str();
            let body = t.strip_prefix('+').unwrap_or(t);
            let neg = t.starts_with('-');
            let digits = if neg { &body[1..] } else { body };
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            let mut mag: u64 = 0;
            for b in digits.bytes() {
                mag = match mag
                    .checked_mul(10)
                    .and_then(|m| m.checked_add((b - b'0') as u64))
                {
                    Some(m) => m,
                    None => return true,
                };
            }
            if neg {
                mag > 9223372036854775808u64
            } else {
                mag > i64::MAX as u64
            }
        }
        _ => false,
    }
}

#[derive(Debug)]
pub(crate) enum RegionReject {
    Order,
    Extreme,
    OverCap(i128, i128),
}

pub(crate) fn validate_region(
    l: i64,
    t: i64,
    r: i64,
    b: i64,
    max_edge: i64,
) -> Result<(i64, i64), RegionReject> {
    if r <= l || b <= t {
        return Err(RegionReject::Order);
    }
    for c in [l, t, r, b] {
        if c < i32::MIN as i64 || c > i32::MAX as i64 {
            return Err(RegionReject::Extreme);
        }
    }
    let w = (r as i128) - (l as i128);
    let h = (b as i128) - (t as i128);
    if w > max_edge as i128 || h > max_edge as i128 {
        return Err(RegionReject::OverCap(w, h));
    }
    Ok((w as i64, h as i64))
}

fn coerce_int(v: &Value) -> Result<i64, (String, String)> {
    if is_int_overflow(v) {
        return Err((int_overflow_err(v), "int_parsing".to_string()));
    }
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    Ok(u as i64)
                } else {
                    Err((
                        "Input should be a valid integer".to_string(),
                        "int_type".to_string(),
                    ))
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && (-9223372036854775808.0..9223372036854775808.0).contains(&f)
                {
                    Ok(f.trunc() as i64)
                } else {
                    Err((
                        "Input should be a valid integer, got a number with a fractional part"
                            .to_string(),
                        "int_from_float".to_string(),
                    ))
                }
            } else {
                Err((
                    "Input should be a valid integer".to_string(),
                    "int_type".to_string(),
                ))
            }
        }
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            let t = t.as_str();
            let body = t.strip_prefix('+').unwrap_or(t);
            let neg = t.starts_with('-');
            let digits = if neg { &body[1..] } else { body };
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                let mut mag: u64 = 0;
                let mut ok = true;
                for b in digits.bytes() {
                    mag = match mag
                        .checked_mul(10)
                        .and_then(|m| m.checked_add((b - b'0') as u64))
                    {
                        Some(m) => m,
                        None => {
                            ok = false;
                            break;
                        }
                    };
                }
                if ok {
                    if neg {
                        if mag == 9223372036854775808u64 {
                            return Ok(i64::MIN);
                        }
                        if mag <= i64::MAX as u64 {
                            return Ok(-(mag as i64));
                        }
                    } else if mag <= i64::MAX as u64 {
                        return Ok(mag as i64);
                    }
                }
            }
            Err((
                "Input should be a valid integer, unable to parse string as an integer".to_string(),
                "int_parsing".to_string(),
            ))
        }
        _ => Err((
            "Input should be a valid integer".to_string(),
            "int_type".to_string(),
        )),
    }
}

fn coerce_bool(v: &Value) -> Result<bool, (String, String)> {
    const E: (String, String) = (String::new(), String::new());
    let _ = E;
    match v {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    Ok(false)
                } else if i == 1 {
                    Ok(true)
                } else {
                    Err((
                        "Input should be a valid boolean".to_string(),
                        "bool_type".to_string(),
                    ))
                }
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    Ok(false)
                } else if f == 1.0 {
                    Ok(true)
                } else {
                    Err((
                        "Input should be a valid boolean".to_string(),
                        "bool_type".to_string(),
                    ))
                }
            } else {
                Err((
                    "Input should be a valid boolean".to_string(),
                    "bool_type".to_string(),
                ))
            }
        }
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" | "t" => Ok(true),
            "false" | "0" | "no" | "n" | "off" | "f" => Ok(false),
            _ => Err((
                "Input should be a valid boolean".to_string(),
                "bool_type".to_string(),
            )),
        },
        _ => Err((
            "Input should be a valid boolean".to_string(),
            "bool_type".to_string(),
        )),
    }
}

fn coerce_str(v: &Value) -> Result<String, (String, String)> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(true) => Ok("True".to_string()),
        Value::Bool(false) => Ok("False".to_string()),
        _ => Err((
            "Input should be a valid string".to_string(),
            "string_type".to_string(),
        )),
    }
}

fn opt_int(args: &Map<String, Value>, errs: &mut Vec<VErr>, name: &str) -> Option<Option<i64>> {
    match args.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(v) => match coerce_int(v) {
            Ok(i) => Some(Some(i)),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn opt_str(args: &Map<String, Value>, errs: &mut Vec<VErr>, name: &str) -> Option<Option<String>> {
    match args.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(v) => match coerce_str(v) {
            Ok(s) => Some(Some(s)),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn opt_bool(args: &Map<String, Value>, errs: &mut Vec<VErr>, name: &str) -> Option<Option<bool>> {
    match args.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(v) => match coerce_bool(v) {
            Ok(b) => Some(Some(b)),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn req_int(args: &Map<String, Value>, errs: &mut Vec<VErr>, name: &str, dflt: i64) -> Option<i64> {
    match args.get(name) {
        None => Some(dflt),
        Some(Value::Null) => {
            errs.push(VErr {
                loc: name.to_string(),
                msg: "Input should be a valid integer".to_string(),
                typ: "int_type".to_string(),
                iv: "None".to_string(),
                it: "NoneType".to_string(),
            });
            None
        }
        Some(v) => match coerce_int(v) {
            Ok(i) => Some(i),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn req_str(
    args: &Map<String, Value>,
    errs: &mut Vec<VErr>,
    name: &str,
    dflt: &str,
) -> Option<String> {
    match args.get(name) {
        None => Some(dflt.to_string()),
        Some(Value::Null) => {
            errs.push(VErr {
                loc: name.to_string(),
                msg: "Input should be a valid string".to_string(),
                typ: "string_type".to_string(),
                iv: "None".to_string(),
                it: "NoneType".to_string(),
            });
            None
        }
        Some(v) => match coerce_str(v) {
            Ok(s) => Some(s),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn req_bool(args: &Map<String, Value>, errs: &mut Vec<VErr>, name: &str) -> Option<bool> {
    match args.get(name) {
        None => Some(false),
        Some(Value::Null) => {
            errs.push(VErr {
                loc: name.to_string(),
                msg: "Input should be a valid boolean".to_string(),
                typ: "bool_type".to_string(),
                iv: "None".to_string(),
                it: "NoneType".to_string(),
            });
            None
        }
        Some(v) => match coerce_bool(v) {
            Ok(b) => Some(b),
            Err((msg, typ)) => {
                errs.push(VErr {
                    loc: name.to_string(),
                    msg,
                    typ,
                    iv: render_iv(v),
                    it: input_type_of(v).to_string(),
                });
                None
            }
        },
    }
}

fn check_no_extra(args: &Map<String, Value>, errs: &mut Vec<VErr>, known: &[&str]) {
    for (k, v) in args.iter() {
        if !known.contains(&k.as_str()) {
            errs.push(VErr {
                loc: k.clone(),
                msg: "Unexpected keyword argument".to_string(),
                typ: "unexpected_keyword_argument".to_string(),
                iv: render_iv(v),
                it: input_type_of(v).to_string(),
            });
        }
    }
}

fn missing_arg(_tool: &str, args: &Map<String, Value>, field: &str) -> VErr {
    VErr {
        loc: field.to_string(),
        msg: "Missing required argument".to_string(),
        typ: "missing_argument".to_string(),
        iv: render_iv(&Value::Object(args.clone())),
        it: "dict".to_string(),
    }
}

fn py_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    let s = format!("{f}");
    if s.contains(['.', 'e', 'E']) {
        s
    } else {
        format!("{s}.0")
    }
}

fn py_json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{08}' => o.push_str("\\b"),
            '\u{0C}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => {
                o.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) < 0x7F => o.push(c),
            c => {
                let n = c as u32;
                if n <= 0xFFFF {
                    o.push_str(&format!("\\u{n:04x}"));
                } else {
                    let v = n - 0x10000;
                    o.push_str(&format!(
                        "\\u{:04x}\\u{:04x}",
                        0xD800 + (v >> 10),
                        0xDC00 + (v & 0x3FF)
                    ));
                }
            }
        }
    }
    o.push('"');
    o
}

fn py_dumps_sep(v: &Value, kv: &str, item: &str) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                py_float(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        Value::String(s) => py_json_str(s),
        Value::Array(a) => {
            let parts: Vec<String> = a.iter().map(|x| py_dumps_sep(x, kv, item)).collect();
            format!("[{}]", parts.join(item))
        }
        Value::Object(m) => {
            let parts: Vec<String> = m
                .iter()
                .map(|(k, x)| format!("{}{}{}", py_json_str(k), kv, py_dumps_sep(x, kv, item)))
                .collect();
            format!("{{{}}}", parts.join(item))
        }
    }
}

pub fn py_dumps(v: &Value) -> String {
    py_dumps_sep(v, ": ", ", ")
}

pub fn py_repr_value(v: &Value) -> String {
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
                py_float(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => {
            let parts: Vec<String> = a.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(m) => {
            let parts: Vec<String> = m
                .iter()
                .map(|(k, x)| format!("{}: {}", py_repr_str(k), py_repr_value(x)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn jstr(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

fn text_block(s: &str) -> String {
    format!("{{\"text\":{},\"type\":\"text\"}}", jstr(s))
}

fn image_block(b64: &str, mime: &str) -> String {
    format!(
        "{{\"data\":{},\"mimeType\":{},\"type\":\"image\"}}",
        jstr(b64),
        jstr(mime)
    )
}

fn structured_of_text(s: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Array(a)) => {
            let mut m = Map::new();
            m.insert("windows".to_string(), Value::Array(a));
            Some(Value::Object(m))
        }
        Ok(v @ Value::Object(_)) => Some(v),
        _ => None,
    }
}

pub(crate) fn payload_is_err(sc: &Value) -> bool {
    match sc.get("ok") {
        Some(Value::Bool(false)) => match sc.get("results").and_then(|r| r.as_array()) {
            Some(results) => !results
                .iter()
                .any(|r| r.get("ok") == Some(&Value::Bool(true))),
            None => true,
        },
        _ => false,
    }
}

fn wrapped_text(s: &str) -> String {
    let Some(sc) = structured_of_text(s) else {
        return tool_err_blocks(&[text_block(
            "error: internal: tool payload is not a JSON object or array",
        )]);
    };
    let is_err = payload_is_err(&sc);
    format!(
        "{{\"content\":[{}],\"isError\":{},\"structuredContent\":{}}}",
        text_block(s),
        if is_err { "true" } else { "false" },
        serde_json::to_string(&sc).unwrap()
    )
}

fn err_result_text(s: &str) -> String {
    format!(
        "{{\"content\":[{}],\"isError\":true,\"structuredContent\":{{\"ok\":false,\"error\":{}}}}}",
        text_block(s),
        jstr(s)
    )
}

pub fn screenshot_ok(blocks: &[String], cmap: &Value) -> String {
    format!(
        "{{\"content\":[{}],\"isError\":false,\"structuredContent\":{}}}",
        blocks.join(","),
        serde_json::to_string(cmap).unwrap()
    )
}

pub fn tool_err_blocks(blocks: &[String]) -> String {
    let message = blocks
        .iter()
        .filter_map(|b| serde_json::from_str::<Value>(b).ok())
        .filter_map(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{{\"content\":[{}],\"isError\":true,\"structuredContent\":{{\"ok\":false,\"error\":{}}}}}",
        blocks.join(","),
        jstr(&message)
    )
}

pub(crate) unsafe fn win_text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 512];
    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

pub(crate) unsafe fn win_class(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 256];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let v = &mut *(lp as *mut Vec<isize>);
    v.push(hwnd as isize);
    1
}

pub(crate) fn enum_windows() -> Vec<HWND> {
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        EnumWindows(Some(enum_cb), &mut v as *mut Vec<isize> as LPARAM);
    }
    v.into_iter().map(|x| x as HWND).collect()
}

unsafe extern "system" fn child_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let v = &mut *(lp as *mut Vec<isize>);
    v.push(hwnd as isize);
    1
}

fn enum_child_windows(hwnd: HWND) -> Result<Vec<HWND>, String> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FormatMessageW, FORMAT_MESSAGE_FROM_SYSTEM,
    };
    let mut v: Vec<isize> = Vec::new();
    unsafe {
        SetLastError(0);
        let ok = EnumChildWindows(hwnd, Some(child_cb), &mut v as *mut Vec<isize> as LPARAM);
        if ok == 0 {
            let code = GetLastError();
            if code != 0 {
                let mut buf = vec![0u16; 256];
                let n = FormatMessageW(
                    FORMAT_MESSAGE_FROM_SYSTEM,
                    std::ptr::null(),
                    code,
                    0,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    std::ptr::null(),
                );
                let msg = if n > 0 {
                    String::from_utf16_lossy(&buf[..n as usize])
                        .trim()
                        .to_string()
                } else {
                    "Unknown error".to_string()
                };
                return Err(format!(
                    "EnumChildWindows failed: ({code}, 'EnumChildWindows', '{msg}')"
                ));
            }
        }
        Ok(v.into_iter().map(|x| x as HWND).collect())
    }
}

unsafe extern "system" fn mon_cb(_hm: HMONITOR, _hdc: HDC, rc: *mut RECT, lp: LPARAM) -> BOOL {
    let v = &mut *(lp as *mut Vec<[i32; 4]>);
    let r = &*rc;
    v.push([r.left, r.top, r.right, r.bottom]);
    1
}

unsafe extern "system" fn mon_cb_h(hm: HMONITOR, _hdc: HDC, rc: *mut RECT, lp: LPARAM) -> BOOL {
    let v = &mut *(lp as *mut Vec<([i32; 4], HMONITOR)>);
    let r = &*rc;
    v.push(([r.left, r.top, r.right, r.bottom], hm));
    1
}

fn display_monitors() -> Vec<[i32; 4]> {
    let mut v: Vec<[i32; 4]> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(mon_cb),
            &mut v as *mut Vec<[i32; 4]> as LPARAM,
        );
    }
    v
}

fn display_monitor_handles() -> Vec<([i32; 4], HMONITOR)> {
    let mut v: Vec<([i32; 4], HMONITOR)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(mon_cb_h),
            &mut v as *mut Vec<([i32; 4], HMONITOR)> as LPARAM,
        );
    }
    v
}

fn monitor_device(hmon: HMONITOR) -> String {
    unsafe {
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info as *mut _ as *mut MONITORINFO) == 0 {
            return String::new();
        }
        let raw = info.szDevice;
        let n = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        String::from_utf16_lossy(&raw[..n])
    }
}

fn virtual_rect() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        (vx, vy, vx + vw, vy + vh)
    }
}

pub(crate) fn exe_of_pid(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return "unknown".to_string();
        }
        let mut size: u32 = 512;
        let mut buf = vec![0u16; 512];
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut size);
        CloseHandle(h);
        if r != 0 {
            let path = String::from_utf16_lossy(&buf[..size as usize]);
            let base = path
                .replace('/', "\\")
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .to_string();
            if base.is_empty() {
                "unknown".to_string()
            } else {
                base
            }
        } else {
            "unknown".to_string()
        }
    }
}

pub(crate) fn exe_of_pid_cached(pid: u32, cache: &mut HashMap<u32, String>) -> String {
    if let Some(v) = cache.get(&pid) {
        return v.clone();
    }
    let v = exe_of_pid(pid);
    cache.insert(pid, v.clone());
    v
}

pub(crate) fn process_created(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
    }
}

pub(crate) fn pid_of(hwnd: HWND) -> u32 {
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid
    }
}

fn dwm_rect(hwnd: HWND) -> (Vec<i32>, bool) {
    unsafe {
        let mut rc = RECT::default();
        let ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut rc as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        if ok == 0 && rc.right > rc.left && rc.bottom > rc.top {
            return (vec![rc.left, rc.top, rc.right, rc.bottom], false);
        }
    }
    unsafe {
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc) != 0 {
            (vec![rc.left, rc.top, rc.right, rc.bottom], true)
        } else {
            (vec![0, 0, 0, 0], true)
        }
    }
}

fn cloaked(hwnd: HWND) -> i64 {
    unsafe {
        let mut v: u32 = 0;
        let ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut v as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if ok == 0 {
            v as i64
        } else {
            0
        }
    }
}

fn win_dpi(hwnd: HWND) -> i64 {
    unsafe { GetDpiForWindow(hwnd) as i64 }
}

fn token_elevated(tok: HANDLE) -> Option<bool> {
    unsafe {
        let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len: u32 = 0;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut elev as *mut TOKEN_ELEVATION as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        if ok != 0 {
            Some(elev.TokenIsElevated != 0)
        } else {
            None
        }
    }
}

pub(crate) fn process_elevated(pid: u32) -> Option<bool> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut tok: HANDLE = std::ptr::null_mut();
        let v = if OpenProcessToken(h, TOKEN_QUERY, &mut tok) == 0 {
            None
        } else {
            let v = token_elevated(tok);
            CloseHandle(tok);
            v
        };
        CloseHandle(h);
        v
    }
}

pub(crate) fn self_elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let v = token_elevated(tok).unwrap_or(false);
        CloseHandle(tok);
        v
    }
}

pub(crate) fn uipi_blocked(target_elevated: Option<bool>, self_elev: bool) -> bool {
    matches!(target_elevated, Some(true)) && !self_elev
}

pub(crate) fn window_elevated(hwnd: HWND) -> Option<bool> {
    let pid = pid_of(hwnd);
    if pid == 0 {
        return None;
    }
    process_elevated(pid)
}

pub(crate) fn window_info_trimmed(
    hwnd: HWND,
    cache: &mut HashMap<u32, String>,
) -> Option<Map<String, Value>> {
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return None;
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc) == 0 {
            return None;
        }
        let pid = pid_of(hwnd);
        let (dwm, _fb) = dwm_rect(hwnd);
        let mut m = Map::new();
        m.insert("hwnd".to_string(), Value::from(hwnd as i64));
        m.insert("pid".to_string(), Value::from(pid as i64));
        m.insert(
            "exe".to_string(),
            Value::from(exe_of_pid_cached(pid, cache)),
        );
        m.insert("title".to_string(), Value::from(win_text(hwnd)));
        m.insert(
            "rect".to_string(),
            Value::from(vec![
                rc.left as i64,
                rc.top as i64,
                rc.right as i64,
                rc.bottom as i64,
            ]),
        );
        m.insert(
            "dwm_rect".to_string(),
            Value::from(
                dwm.iter()
                    .map(|v| Value::from(*v as i64))
                    .collect::<Vec<_>>(),
            ),
        );
        m.insert(
            "client_rect".to_string(),
            Value::from(
                crate::target::client_rect_screen(hwnd as i64)
                    .unwrap_or([0, 0, 0, 0])
                    .iter()
                    .map(|v| Value::from(*v))
                    .collect::<Vec<_>>(),
            ),
        );
        m.insert("dpi".to_string(), Value::from(win_dpi(hwnd)));
        Some(m)
    }
}

struct Cand {
    hwnd: HWND,
    pid: u32,
    exe: String,
    title: String,
    class: String,
    foreground: bool,
}

fn candidates() -> Vec<Cand> {
    unsafe {
        let fg = GetForegroundWindow();
        let mut rows: Vec<Cand> = Vec::new();
        let mut cache: HashMap<u32, String> = HashMap::new();
        for h in enum_windows() {
            if IsWindowVisible(h) == 0 {
                continue;
            }
            let pid = pid_of(h);
            rows.push(Cand {
                hwnd: h,
                pid,
                exe: exe_of_pid_cached(pid, &mut cache),
                title: win_text(h),
                class: win_class(h),
                foreground: h == fg,
            });
        }
        rows.sort_by_key(|c| !c.foreground);
        rows
    }
}

fn cand_public(c: &Cand) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("hwnd".to_string(), Value::from(c.hwnd as i64));
    m.insert("pid".to_string(), Value::from(c.pid as i64));
    m.insert("exe".to_string(), Value::from(c.exe.clone()));
    m.insert("title".to_string(), Value::from(c.title.clone()));
    m.insert("foreground".to_string(), Value::from(c.foreground));
    m
}

pub(crate) fn hr_text(hr: i32) -> String {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        FormatMessageW, FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS,
    };
    unsafe {
        let mut buf = vec![0u16; 512];
        let n = FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            hr as u32,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        );
        let msg = if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        };
        let msg = msg.trim_end_matches(|c: char| c.is_whitespace() || c == '\0');
        format!("{msg} ({hr:#010X})")
    }
}

pub(crate) fn win32_text(code: u32) -> String {
    let hr = if code as i32 <= 0 {
        code as i32
    } else {
        ((code & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as i32
    };
    hr_text(hr)
}

pub(crate) fn exe_stem(name: &str) -> String {
    let n = name.to_lowercase();
    if n.ends_with(".exe") {
        n[..n.len() - 4].to_string()
    } else {
        n
    }
}

pub(crate) fn parse_int_loose(val: &str) -> Option<i64> {
    let t = val.trim().replace('_', "");
    let t = t.as_str();
    let body = t.strip_prefix('+').unwrap_or(t);
    let neg = t.starts_with('-');
    let digits = if neg { &body[1..] } else { body };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v: i64 = 0;
    for b in digits.bytes() {
        v = v.checked_mul(10)?.checked_add((b - b'0') as i64)?;
    }
    Some(if neg { -v } else { v })
}

pub(crate) fn parse_selector(sel: &str) -> (String, String) {
    let s = sel.trim().to_string();
    let low = s.to_lowercase();
    for prefix in ["hwnd:", "pid:", "exe:", "title:", "class:"] {
        if low.starts_with(prefix) {
            return (
                prefix[..prefix.len() - 1].to_string(),
                s[prefix.len()..].trim().to_string(),
            );
        }
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return ("hwnd".to_string(), s);
    }
    ("auto".to_string(), s)
}

pub mod burst;
pub mod cancel;
pub mod cap;
pub mod claims;
pub mod deadline;
pub mod dxgi;
#[cfg(test)]
pub mod fixture;
pub mod gate;
pub mod screen;
pub mod serve;
pub mod shot;
pub mod target;
pub mod uia;

const GIT_SHA: &str = env!("PUPPET_GIT_SHA");
const GIT_DIRTY: &str = env!("PUPPET_GIT_DIRTY");

const USAGE: &str = "\
Usage: puppet [OPTIONS]

Serve MCP over stdio. With no arguments this is what an MCP client uses.

Options:
  --help, -h       Print this help to stdout and exit 0
  --version, -V    Print the version to stdout and exit 0

Any other argument (or extra arguments alongside --help/--version) prints
this usage to stderr and exits 2.
";

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [only] if only == "--help" || only == "-h" => {
            print!("{USAGE}");
            return;
        }
        [only] if only == "--version" || only == "-V" => {
            println!(
                "puppet {} ({GIT_SHA}{GIT_DIRTY})",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    }
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
        }
    }
    serve::run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn region_validator_table() {
        assert!(matches!(
            validate_region(5000, 0, 0, 100, 8192),
            Err(RegionReject::Order)
        ));
        assert!(matches!(
            validate_region(0, 100, 100, 0, 8192),
            Err(RegionReject::Order)
        ));
        assert!(matches!(
            validate_region(0, 0, 0, 100, 8192),
            Err(RegionReject::Order)
        ));
        assert!(matches!(
            validate_region(i64::MIN, 0, i64::MAX, 100, 8192),
            Err(RegionReject::Extreme)
        ));
        assert!(matches!(
            validate_region(i64::MIN, 0, 5000, 1, 4096),
            Err(RegionReject::Extreme)
        ));
        assert!(matches!(
            validate_region(0, 0, i64::MAX, 100, 8192),
            Err(RegionReject::Extreme)
        ));
        match validate_region(0, 0, 9000, 100, 8192) {
            Err(RegionReject::OverCap(w, h)) => assert_eq!((w, h), (9000, 100)),
            other => panic!("width>cap must reject OverCap, got: {other:?}"),
        }
        match validate_region(0, 0, 100, 5000, 4096) {
            Err(RegionReject::OverCap(w, h)) => assert_eq!((w, h), (100, 5000)),
            other => panic!("height>cap must reject OverCap, got: {other:?}"),
        }
        assert_eq!(
            validate_region(0, 0, 8192, 100, 8192).expect("edge==cap"),
            (8192, 100)
        );
        assert_eq!(
            validate_region(0, 0, 4096, 4096, 4096).expect("edge==cap"),
            (4096, 4096)
        );
    }

    #[test]
    fn overflow_string_rejected_with_shared_error() {
        let v = json!("9223372036854775808");
        assert!(is_int_overflow(&v));
        let (msg, _) = coerce_int(&v).expect_err("MAX+1 must be rejected");
        assert_eq!(msg, int_overflow_err(&v));
    }

    #[test]
    fn overflow_u64_rejected_with_shared_error() {
        let v = Value::from(u64::MAX);
        assert!(is_int_overflow(&v));
        let (msg, _) = coerce_int(&v).expect_err("u64::MAX must be rejected");
        assert_eq!(msg, int_overflow_err(&v));
    }

    #[test]
    fn overflow_float_rejected_with_shared_error() {
        let v = json!(1e19);
        assert!(is_int_overflow(&v));
        let (msg, _) = coerce_int(&v).expect_err("1e19 must be rejected");
        assert_eq!(msg, int_overflow_err(&v));
    }

    #[test]
    fn in_range_values_still_accepted() {
        assert_eq!(coerce_int(&json!("9223372036854775807")).unwrap(), i64::MAX);
        assert_eq!(
            coerce_int(&json!("-9223372036854775808")).unwrap(),
            i64::MIN
        );
        assert_eq!(coerce_int(&json!(42)).unwrap(), 42);
        assert!(!is_int_overflow(&json!(42)));
        assert!(!is_int_overflow(&json!("-9223372036854775808")));
    }

    #[test]
    fn non_json_payload_is_error_never_string_result() {
        assert!(structured_of_text("not json").is_none());
        assert!(structured_of_text("\"just a string\"").is_none());
        let out = wrapped_text("not json");
        let v: Value = serde_json::from_str(&out).expect("outer frame");
        assert_eq!(v.get("isError"), Some(&Value::from(true)));
        assert_eq!(
            v.get("structuredContent"),
            Some(&json!({
                "ok": false,
                "error": "error: internal: tool payload is not a JSON object or array"
            })),
            "error envelope must carry conforming structuredContent, got: {v}"
        );
    }

    #[test]
    fn err_result_text_emits_conforming_structured_content() {
        let out = err_result_text("boom");
        let v: Value = serde_json::from_str(&out).expect("outer frame");
        assert_eq!(v.get("isError"), Some(&Value::from(true)));
        assert_eq!(
            v.get("structuredContent"),
            Some(&json!({"ok": false, "error": "boom"}))
        );
    }

    #[test]
    fn validation_echo_is_capped() {
        assert_eq!(render_iv(&json!("abc")), "'abc'");
        let long = "x".repeat(200);
        let iv = render_iv(&json!(long));
        assert!(
            iv.contains("(200 chars)"),
            "long string keeps its count: {iv}"
        );
        assert!(
            !iv.contains(&"x".repeat(50)),
            "long string shows only a short prefix: {iv}"
        );
        let mut m = Map::new();
        m.insert("text".to_string(), json!("y".repeat(500)));
        let iv = render_iv(&Value::Object(m));
        assert!(
            iv.chars().count() <= IV_RENDER_MAX_CHARS + 16,
            "container echo capped: {iv}"
        );
        assert!(
            !iv.contains(&"y".repeat(100)),
            "container echo must not carry the full text: {iv}"
        );
        let e = missing_arg(
            "do",
            json!({"text": "z".repeat(500)}).as_object().unwrap(),
            "text",
        );
        assert!(
            !e.iv.contains(&"z".repeat(100)),
            "missing-arg echo capped: {}",
            e.iv
        );
        let big = "9".repeat(300);
        let msg = int_overflow_err(&json!(big));
        assert!(
            msg.contains("does not fit in i64"),
            "overflow wording kept: {msg}"
        );
        assert!(
            !msg.contains(&"9".repeat(150)),
            "overflow literal capped: {msg}"
        );
    }

    #[test]
    fn tool_err_blocks_emits_conforming_structured_content() {
        let out = tool_err_blocks(&[text_block("nope"), text_block("later")]);
        let v: Value = serde_json::from_str(&out).expect("outer frame");
        assert_eq!(v.get("isError"), Some(&Value::from(true)));
        assert_eq!(
            v.get("structuredContent"),
            Some(&json!({"ok": false, "error": "nope\nlater"}))
        );
    }
}
