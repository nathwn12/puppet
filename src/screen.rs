use crate::cap::{bitblt_grab, finalize, Img};
use crate::dxgi::{dxgi_grab, dxgi_outputs, pick_output};
use crate::shot::capture_window;
use crate::{
    display_monitor_handles, display_monitors, image_block, monitor_device, py_round_n,
    screenshot_ok, text_block, tool_err_blocks, virtual_rect, FORMULA,
};
use base64::Engine as _;
use serde_json::{Map, Value};
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const MAX_GRAB_EDGE: i64 = 8192;

type VirtualRect = (i32, i32, i32, i32);

pub struct ShotArgs {
    pub display: i64,
    pub region: Option<Vec<Value>>,
    pub window: Option<String>,
    pub max_px: Option<i64>,
    pub fmt: String,
    pub quality: Option<i64>,
    pub grid: bool,
    pub allow_crop_fallback: bool,
    /// Optional absolute path: the exact encoded bytes are also written to
    /// this path (parent dirs created) and the payload gains
    /// `out:{path,bytes,fmt}`. The format follows `fmt` (jpeg by default,
    /// including when `out` is set and `fmt` is omitted). The inline image still returns.
    pub out: Option<String>,
    pub overwrite: bool,
    /// Structured target lock (object or selector string); wins over
    /// `window` when present. Captured without activation or restore.
    pub target: Option<Value>,
    /// Optional element path (or `ref` from `elements`): crop the capture to
    /// that control's rectangle instead of the whole window.
    pub element: Option<String>,
    /// Optional fingerprint the caller verified against its snapshot. A
    /// mismatch refuses with `stale_ref` and no image.
    pub expect_fp: Option<String>,
}

pub(crate) fn revalidate_locked(locked: &Option<crate::target::TargetLock>) -> Result<(), String> {
    match locked {
        Some(l) => l.revalidate().map_err(|e| e.text()),
        None => Ok(()),
    }
}

type WindowResolve = (
    Option<windows_sys::Win32::Foundation::HWND>,
    Option<String>,
    Option<Vec<Map<String, Value>>>,
);

/// Screenshot domain error: the aggregated text block is unchanged for
/// legacy clients; P2a reports it as a real tool failure (`isError: true`).
pub fn shot_err_list(items: Vec<String>) -> String {
    tool_err_blocks(&[text_block(&serde_json::to_string(&items).unwrap())])
}

fn warnings_of(quality: Option<i64>, applied: i64, fmt: &str) -> Vec<Value> {
    let Some(req) = quality else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if !(1..=100).contains(&req) {
        let mut w = Map::new();
        w.insert("code".to_string(), Value::from("quality_clamped"));
        w.insert("field".to_string(), Value::from("quality"));
        w.insert("requested".to_string(), Value::from(req));
        w.insert("applied".to_string(), Value::from(applied));
        out.push(Value::Object(w));
    }
    if fmt == "png" {
        let mut w = Map::new();
        w.insert("code".to_string(), Value::from("quality_ignored"));
        w.insert("field".to_string(), Value::from("quality"));
        w.insert("requested".to_string(), Value::from(req));
        w.insert("applied".to_string(), Value::Null);
        out.push(Value::Object(w));
    }
    out
}

fn py_int_elem(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                if u <= i64::MAX as u64 {
                    Some(u as i64)
                } else {
                    None
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && (-9223372036854775808.0..9223372036854775808.0).contains(&f) {
                    Some(f.trunc() as i64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::String(s) => {
            let t = s.trim().replace('_', "");
            let t = t.as_str();
            let body = t.strip_prefix('+').unwrap_or(t);
            let neg = t.starts_with('-');
            let digits = if neg { &body[1..] } else { body };
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut mag: u64 = 0;
            for b in digits.bytes() {
                mag = mag.checked_mul(10)?.checked_add((b - b'0') as u64)?;
            }
            if neg {
                if mag == 9223372036854775808u64 {
                    return Some(i64::MIN);
                }
                if mag <= i64::MAX as u64 {
                    return Some(-(mag as i64));
                }
                None
            } else if mag <= i64::MAX as u64 {
                Some(mag as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_region(region: &Option<Vec<Value>>) -> Result<Option<[i64; 4]>, String> {
    match region {
        None => Ok(None),
        Some(v) => {
            if v.len() != 4 {
                return Err("error: bad_region: region must be [left,top,right,bottom] in virtual-desktop px".to_string());
            }
            let mut r = [0i64; 4];
            for (i, x) in v.iter().enumerate() {
                if crate::is_int_overflow(x) {
                    return Err(crate::int_overflow_err(x));
                }
                match py_int_elem(x) {
                    Some(n) => r[i] = n,
                    None => return Err("error: bad_region: region must be [left,top,right,bottom] in virtual-desktop px".to_string()),
                }
            }
            if r[2] <= r[0] || r[3] <= r[1] {
                return Err(
                    "error: bad_region: region must have right>left and bottom>top".to_string(),
                );
            }
            Ok(Some(r))
        }
    }
}

fn element_path_arg(s: &str, hwnd: i64) -> String {
    let t = s.trim();
    let t = t.strip_prefix("path:").map(str::trim).unwrap_or(t);
    let prefix = format!("{hwnd}.");
    match t.strip_prefix(&prefix) {
        Some(rest) => rest.to_string(),
        None => t.to_string(),
    }
}

fn cursor_xy(fallback: (i64, i64)) -> (i64, i64) {
    unsafe {
        let mut pt = std::mem::zeroed::<POINT>();
        if GetCursorPos(&mut pt) != 0 {
            (pt.x as i64, pt.y as i64)
        } else {
            fallback
        }
    }
}

fn monitors_block() -> (Vec<[i32; 4]>, i64, VirtualRect) {
    let mons = display_monitors();
    let (vx, vy, vr, vb) = virtual_rect();
    let n = mons.len() as i64;
    (mons, n, (vx, vy, vr, vb))
}

fn cmaps_monitors(n: i64, v: VirtualRect, rects: &[[i32; 4]]) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("count".to_string(), Value::from(n));
    m.insert(
        "rects".to_string(),
        Value::from(
            rects
                .iter()
                .map(|r| Value::from(vec![r[0] as i64, r[1] as i64, r[2] as i64, r[3] as i64]))
                .collect::<Vec<_>>(),
        ),
    );
    m.insert(
        "origin".to_string(),
        Value::from(vec![v.0 as i64, v.1 as i64]),
    );
    m.insert(
        "virtual".to_string(),
        Value::from(vec![v.0 as i64, v.1 as i64, v.2 as i64, v.3 as i64]),
    );
    m
}

pub fn screenshot_window(a: &ShotArgs) -> String {
    use windows_sys::Win32::Foundation::HWND;
    let fg_before = unsafe { GetForegroundWindow() as i64 };
    let mut cur0 = POINT { x: 0, y: 0 };
    let cur_before = unsafe {
        if GetCursorPos(&mut cur0) != 0 {
            (cur0.x as i64, cur0.y as i64)
        } else {
            (-1, -1)
        }
    };
    let spec_v: Option<Value> = match (a.target.as_ref(), a.window.as_ref()) {
        (Some(v), _) => Some(v.clone()),
        (None, Some(sel)) => Some(Value::String(sel.clone())),
        (None, None) => None,
    };
    let mut locked: Option<crate::target::TargetLock> = None;
    let (hwnd, err, cands): WindowResolve = match spec_v {
        Some(v) => match crate::target::TargetSpec::parse(&v) {
            Err(e) => (None, Some(e.text()), e.candidates.clone()),
            Ok(spec) => match crate::target::lock(&spec) {
                Err(e) => (None, Some(e.text()), e.candidates.clone()),
                Ok(l) => {
                    let h = l.hwnd as HWND;
                    locked = Some(l);
                    (Some(h), None, None)
                }
            },
        },
        None => (
            None,
            Some("error: bad_window: need window or target".to_string()),
            None,
        ),
    };
    if hwnd.is_none() {
        let mut items = vec![format!("error: {}", err.unwrap())];
        if let Some(c) = cands {
            let mut obj = Map::new();
            obj.insert(
                "candidates".to_string(),
                Value::Array(c.into_iter().map(Value::Object).collect()),
            );
            items.push(crate::py_dumps(&Value::Object(obj)));
        }
        return shot_err_list(items);
    }
    let hwnd = hwnd.unwrap();
    let region = match parse_region(&a.region) {
        Ok(r) => r,
        Err(e) => return shot_err_list(vec![e]),
    };
    let element = match a.element.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    };
    if element.is_some() && region.is_some() {
        return shot_err_list(vec![
            "error: bad_region: region cannot be combined with element".to_string(),
        ]);
    }
    if let Err(e) = revalidate_locked(&locked) {
        return shot_err_list(vec![format!("error: {}", e)]);
    }
    let cap = match unsafe { capture_window(hwnd, a.allow_crop_fallback) } {
        Ok(c) => c,
        Err(e) => return shot_err_list(vec![e]),
    };
    let (dl, dt) = (cap.dwm[0] as i64, cap.dwm[1] as i64);
    let (sw, sh) = (cap.img.w as i64, cap.img.h as i64);
    let capture_rect = [dl, dt, dl + sw, dt + sh];
    let mut element_block: Option<Map<String, Value>> = None;
    let (kind, cx0, cy0, cx1, cy1) = match element {
        Some(sel) => {
            let path = element_path_arg(&sel, hwnd as i64);
            let (dwm_before, _) = crate::dwm_rect(hwnd);
            if dwm_before != cap.dwm {
                return shot_err_list(vec![format!(
                    "error: capture_unavailable: {}",
                    crate::shot::moved_capture_text(&cap.dwm, &dwm_before)
                )]);
            }
            let spot = match crate::shot::locate_element(hwnd, &path) {
                Ok(s) => s,
                Err(e) => return shot_err_list(vec![format!("error: {e}")]),
            };
            let (dwm_after, _) = crate::dwm_rect(hwnd);
            if dwm_after != cap.dwm {
                return shot_err_list(vec![format!(
                    "error: capture_unavailable: {}",
                    crate::shot::moved_capture_text(&cap.dwm, &dwm_after)
                )]);
            }
            let want = a
                .expect_fp
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(w) = want.as_deref() {
                if spot.fp != w {
                    return shot_err_list(vec![format!(
                        "error: {}",
                        crate::shot::stale_ref_text(&path, w, &spot.fp)
                    )]);
                }
            }
            let crop = match crate::shot::element_crop_rect(&spot.rect, capture_rect) {
                Some(c) => c,
                None => {
                    return shot_err_list(vec![format!(
                        "error: {}",
                        crate::shot::offscreen_element_text(&path, &spot.rect, &capture_rect)
                    )])
                }
            };
            let matched = want.as_deref().map(|w| w == spot.fp);
            let mut eb = Map::new();
            eb.insert("path".to_string(), Value::from(path));
            eb.insert("fp".to_string(), Value::from(spot.fp));
            eb.insert(
                "expect_fp".to_string(),
                want.map(|w| {
                    let (w, _) = crate::shot::cap_text(&w);
                    Value::from(w)
                })
                .unwrap_or(Value::Null),
            );
            eb.insert(
                "fp_matched".to_string(),
                matched.map(Value::from).unwrap_or(Value::Null),
            );
            eb.insert("backend".to_string(), Value::from(spot.backend));
            eb.insert("role".to_string(), Value::from(spot.role));
            let (name, _) = crate::shot::cap_text(&spot.name);
            eb.insert("name".to_string(), Value::from(name));
            eb.insert("auto_id".to_string(), Value::from(spot.auto_id));
            eb.insert("invokable".to_string(), Value::from(spot.invokable));
            eb.insert(
                "rect".to_string(),
                Value::from(
                    spot.rect
                        .iter()
                        .map(|v| Value::from(*v))
                        .collect::<Vec<_>>(),
                ),
            );
            element_block = Some(eb);
            ("element", crop[0], crop[1], crop[2], crop[3])
        }
        None => match region {
            Some(r) => (
                "region",
                dl.max(r[0]),
                dt.max(r[1]),
                (dl + sw).min(r[2]),
                (dt + sh).min(r[3]),
            ),
            None => ("window", dl, dt, dl + sw, dt + sh),
        },
    };
    if cx1 <= cx0 || cy1 <= cy0 {
        return shot_err_list(vec![
            "error: empty_crop: crop rect is empty/outside the capture".to_string(),
        ]);
    }
    let (bx0, by0, bx1, by1) = (
        (cx0 - dl) as usize,
        (cy0 - dt) as usize,
        (cx1 - dl) as usize,
        (cy1 - dt) as usize,
    );
    let img = if (bx0, by0, bx1, by1) != (0, 0, sw as usize, sh as usize) {
        let cw = bx1 - bx0;
        let ch = by1 - by0;
        let mut px = vec![0u8; cw * ch * 3];
        for y in 0..ch {
            let s = ((by0 + y) * sw as usize + bx0) * 3;
            let d = y * cw * 3;
            px[d..d + cw * 3].copy_from_slice(&cap.img.px[s..s + cw * 3]);
        }
        Img {
            w: (cx1 - cx0) as i32,
            h: (cy1 - cy0) as i32,
            px,
        }
    } else {
        cap.img
    };
    let (src_w, src_h) = (cx1 - cx0, cy1 - cy0);
    let (data, iw, ih, scale, f, q) = match finalize(img, a.max_px, &a.fmt, a.quality, a.grid) {
        Ok(v) => v,
        Err(e) => return shot_err_list(vec![e]),
    };
    let out_obj: Option<Map<String, Value>> = match a.out.as_deref() {
        None => None,
        Some(path) => match crate::cap::write_bytes_out(path, &data, a.overwrite) {
            Ok(()) => Some(crate::cap::out_object(path, data.len(), &f)),
            Err(e) => return shot_err_list(vec![e]),
        },
    };
    let (curx, cury) = cursor_xy((dl, dt));
    let (mons, n_mon, vrt) = monitors_block();
    let mut cmap = Map::new();
    let mut im = Map::new();
    im.insert("w".to_string(), Value::from(iw));
    im.insert("h".to_string(), Value::from(ih));
    im.insert("format".to_string(), Value::from(f.clone()));
    im.insert(
        "quality".to_string(),
        if f == "jpeg" {
            Value::from(q)
        } else {
            Value::Null
        },
    );
    im.insert("grid".to_string(), Value::from(a.grid));
    cmap.insert("image".to_string(), Value::from(im));
    let mut src = Map::new();
    src.insert("x".to_string(), Value::from(cx0));
    src.insert("y".to_string(), Value::from(cy0));
    src.insert("w".to_string(), Value::from(src_w));
    src.insert("h".to_string(), Value::from(src_h));
    src.insert("kind".to_string(), Value::from(kind));
    cmap.insert("source".to_string(), Value::from(src));
    let mut win = Map::new();
    win.insert("hwnd".to_string(), Value::from(cap.hwnd));
    win.insert("pid".to_string(), Value::from(cap.pid as i64));
    win.insert("exe".to_string(), Value::from(cap.exe));
    win.insert("title".to_string(), Value::from(cap.title));
    win.insert(
        "dwm_rect".to_string(),
        Value::from(
            cap.dwm
                .iter()
                .map(|v| Value::from(*v as i64))
                .collect::<Vec<_>>(),
        ),
    );
    win.insert("cloaked".to_string(), Value::from(cap.cloaked));
    win.insert("minimized".to_string(), Value::from(false));
    win.insert(
        "foreground".to_string(),
        Value::from(unsafe { GetForegroundWindow() as i64 == cap.hwnd }),
    );
    cmap.insert("window".to_string(), Value::from(win));
    cmap.insert("scale".to_string(), Value::from(scale));
    cmap.insert(
        "monitors".to_string(),
        Value::from(cmaps_monitors(n_mon, vrt, &mons)),
    );
    let mut cur = Map::new();
    cur.insert("x".to_string(), Value::from(curx));
    cur.insert("y".to_string(), Value::from(cury));
    cmap.insert("cursor".to_string(), Value::from(cur));
    let mut capt = Map::new();
    capt.insert("backend".to_string(), Value::from(cap.backend));
    capt.insert("ms".to_string(), Value::from(py_round_n(cap.ms, 3)));
    capt.insert("rect_source".to_string(), Value::from(cap.rect_source));
    capt.insert(
        "rect_delta_px".to_string(),
        Value::from(
            cap.rect_delta
                .iter()
                .map(|v| Value::from(*v as i64))
                .collect::<Vec<_>>(),
        ),
    );
    capt.insert("detector".to_string(), Value::from(cap.detector));
    capt.insert("blank_check".to_string(), Value::from(cap.blank_check));
    capt.insert("stale".to_string(), Value::from(cap.stale));
    capt.insert(
        "moved_during_capture".to_string(),
        Value::from(cap.moved_during_capture),
    );
    capt.insert(
        "note".to_string(),
        match cap.note {
            Some(n) => Value::from(n),
            None => Value::Null,
        },
    );
    if let Some(pf) = cap.print_flags {
        capt.insert("print_flags".to_string(), Value::from(pf));
    }
    cmap.insert("capture".to_string(), Value::from(capt));
    cmap.insert("formula".to_string(), Value::from(FORMULA));
    if let Some(eb) = element_block {
        cmap.insert("element".to_string(), Value::Object(eb));
    }
    let warnings = warnings_of(a.quality, q, &f);
    if !warnings.is_empty() {
        cmap.insert("warnings".to_string(), Value::from(warnings));
    }
    if let Some(o) = out_obj {
        cmap.insert("out".to_string(), Value::from(o));
    }
    let mut cur1 = POINT { x: 0, y: 0 };
    let cur_after = unsafe {
        if GetCursorPos(&mut cur1) != 0 {
            (cur1.x as i64, cur1.y as i64)
        } else {
            (-1, -1)
        }
    };
    cmap.insert(
        "foregroundUnchanged".to_string(),
        Value::from(unsafe { GetForegroundWindow() as i64 } == fg_before),
    );
    cmap.insert(
        "cursorUnchanged".to_string(),
        Value::from(cur_after == cur_before),
    );
    let mime = if f == "png" {
        "image/png"
    } else {
        "image/jpeg"
    };
    let blocks = vec![
        image_block(
            &base64::engine::general_purpose::STANDARD.encode(&data),
            mime,
        ),
        text_block(&crate::py_dumps(&Value::Object(cmap.clone()))),
    ];
    screenshot_ok(&blocks, &Value::Object(cmap))
}

/// 0-based monitor choice over the `EnumDisplayMonitors` list. Shared by the
/// GDI rect leg and the DXGI output leg so both index the same monitor.
pub fn monitor_rect(mons: &[[i32; 4]], display: i64) -> Result<[i32; 4], String> {
    if display < 0 || display >= mons.len() as i64 {
        return Err(format!(
            "error: internal: display {display} out of range (0..{})",
            mons.len() as i64 - 1
        ));
    }
    Ok(mons[display as usize])
}

fn dxgi_match_output(display: i64, mons: &[[i32; 4]]) -> Result<(u32, u32), String> {
    let rect = monitor_rect(mons, display)?;
    let handles = display_monitor_handles();
    let (hmon, device) = handles
        .get(display as usize)
        .map(|(_, h)| (*h as i64, monitor_device(*h)))
        .unwrap_or((0, String::new()));
    let outputs = dxgi_outputs()?;
    pick_output(rect, hmon, &device, &outputs)
}

#[cfg(test)]
thread_local! {
    static FG_SCRIPT: std::cell::RefCell<Vec<i64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn next_scripted_fg() -> Option<i64> {
    FG_SCRIPT.with(|s| {
        let mut q = s.borrow_mut();
        match q.len() {
            0 => None,
            1 => Some(q[0]),
            _ => Some(q.remove(0)),
        }
    })
}

#[cfg(test)]
fn script_foreground(values: &[i64]) {
    FG_SCRIPT.with(|s| *s.borrow_mut() = values.to_vec());
}

fn foreground_window() -> HWND {
    #[cfg(test)]
    if let Some(h) = next_scripted_fg() {
        return h as HWND;
    }
    unsafe { GetForegroundWindow() }
}

pub fn screenshot_desktop(a: &ShotArgs) -> String {
    let fg_at_entry = foreground_window();
    let fg_before = fg_at_entry as i64;
    let mut cur0 = POINT { x: 0, y: 0 };
    let cur_before = unsafe {
        if GetCursorPos(&mut cur0) != 0 {
            (cur0.x as i64, cur0.y as i64)
        } else {
            (-1, -1)
        }
    };
    let (vx, vy, vr, vb) = virtual_rect();
    let mons = display_monitors();
    let n_mon = mons.len() as i64;
    let (gl, gt, gw, gh, kind, grab_scope): (i64, i64, i64, i64, String, String) =
        if a.display == -1 {
            (
                vx as i64,
                vy as i64,
                (vr - vx) as i64,
                (vb - vy) as i64,
                "virtual".to_string(),
                "virtual".to_string(),
            )
        } else {
            let m = match monitor_rect(&mons, a.display) {
                Ok(m) => m,
                Err(e) => return shot_err_list(vec![e]),
            };
            (
                m[0] as i64,
                m[1] as i64,
                (m[2] - m[0]) as i64,
                (m[3] - m[1]) as i64,
                "monitor".to_string(),
                "monitor".to_string(),
            )
        };
    let region = match parse_region(&a.region) {
        Ok(r) => r,
        Err(e) => return shot_err_list(vec![e]),
    };
    if let Some(r) = &region {
        match crate::validate_region(r[0], r[1], r[2], r[3], MAX_GRAB_EDGE) {
            Ok(_) => {}
            Err(crate::RegionReject::Order) => {
                return shot_err_list(vec![
                    "error: bad_region: region must have right>left and bottom>top".to_string(),
                ]);
            }
            Err(crate::RegionReject::Extreme) => {
                return shot_err_list(vec![
                    "error: bad_region: region coordinates outside i32 range (would truncate on cast)"
                        .to_string(),
                ]);
            }
            Err(crate::RegionReject::OverCap(rw, rh)) => {
                return shot_err_list(vec![format!(
                    "error: bad_region: region edges absurd (>8192, got {rw}x{rh})"
                )]);
            }
        }
    }
    let (cx0, cy0, cx1, cy1, kind): (i64, i64, i64, i64, String) = match region {
        Some(r) => (
            gl.max(r[0]),
            gt.max(r[1]),
            (gl + gw).min(r[2]),
            (gt + gh).min(r[3]),
            "region".to_string(),
        ),
        None => (gl, gt, gl + gw, gt + gh, kind),
    };
    if cx1 <= cx0 || cy1 <= cy0 {
        return shot_err_list(vec![
            "error: empty_crop: crop rect is empty/outside the capture".to_string(),
        ]);
    }
    let mut note: Option<String> = if n_mon > 1 && grab_scope == "virtual" {
        if kind == "virtual" {
            Some(format!(
                "virtual span across {n_mon} monitors is per-output for DXGI; grabbed directly with GDI"
            ))
        } else {
            Some(format!("crop on a {n_mon}-monitor desktop; GDI grabs the rect directly (DXGI is per-output full-frame)"))
        }
    } else {
        None
    };
    let t0 = Instant::now();
    let force_gdi = n_mon > 1 && grab_scope == "virtual";
    let (mut img, backend): (Img, String) = if kind == "region" {
        let (cw, ch) = (cx1 - cx0, cy1 - cy0);
        note = Some("region grabbed directly via GDI (no full-frame grab)".to_string());
        match bitblt_grab(cx0 as i32, cy0 as i32, cw as i32, ch as i32) {
            Ok(im) => (im, "gdi".to_string()),
            Err(e) => return shot_err_list(vec![format!("error: capture_failed: {e}")]),
        }
    } else {
        if gw > MAX_GRAB_EDGE || gh > MAX_GRAB_EDGE {
            return shot_err_list(vec![format!(
                "error: capture_failed: request edges absurd (>8192, got {gw}x{gh})"
            )]);
        }
        if force_gdi {
            match bitblt_grab(gl as i32, gt as i32, gw as i32, gh as i32) {
                Ok(im) => (im, "gdi".to_string()),
                Err(e) => return shot_err_list(vec![format!("error: capture_failed: {e}")]),
            }
        } else {
            let matched: Result<(u32, u32), String> = if grab_scope == "monitor" {
                dxgi_match_output(a.display, &mons)
            } else {
                let handles = display_monitor_handles();
                let (hmon, device) = handles
                    .first()
                    .map(|(_, h)| (*h as i64, monitor_device(*h)))
                    .unwrap_or((0, String::new()));
                match dxgi_outputs() {
                    Ok(outs) => pick_output(
                        [gl as i32, gt as i32, (gl + gw) as i32, (gt + gh) as i32],
                        hmon,
                        &device,
                        &outs,
                    ),
                    Err(e) => Err(e),
                }
            };
            match matched {
                Err(e) => {
                    note = Some(match note {
                        Some(n) => format!("{n}; dxgi output unmatched ({e}); gdi"),
                        None => format!("dxgi output unmatched ({e}); gdi"),
                    });
                    match bitblt_grab(gl as i32, gt as i32, gw as i32, gh as i32) {
                        Ok(im) => (im, "gdi".to_string()),
                        Err(e) => {
                            return shot_err_list(vec![format!("error: capture_failed: {e}")])
                        }
                    }
                }
                Ok((ai, oi)) => match dxgi_grab(ai, oi, gw as i32, gh as i32) {
                    Ok(im) => (im, "dxgi".to_string()),
                    Err(fb) => {
                        eprintln!("puppet: dxgi unavailable ({fb}), using gdi");
                        match bitblt_grab(gl as i32, gt as i32, gw as i32, gh as i32) {
                            Ok(im) => (im, "gdi".to_string()),
                            Err(e) => {
                                return shot_err_list(vec![format!("error: capture_failed: {e}")])
                            }
                        }
                    }
                },
            }
        }
    };
    let (gl, gt, gw, gh) = if kind == "region" {
        (cx0, cy0, cx1 - cx0, cy1 - cy0)
    } else {
        (gl, gt, gw, gh)
    };
    let cap_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (curx, cury) = cursor_xy((gl, gt));
    if (img.w as i64, img.h as i64) != (gw, gh) {
        return shot_err_list(vec![format!(
            "error: capture_failed: backend {backend} returned {}x{} for a {gw}x{gh} request",
            img.w, img.h
        )]);
    }
    let (bx0, by0, bx1, by1) = (
        (cx0 - gl).max(0) as usize,
        (cy0 - gt).max(0) as usize,
        ((cx1 - gl).min(img.w as i64)) as usize,
        ((cy1 - gt).min(img.h as i64)) as usize,
    );
    if bx1 <= bx0 || by1 <= by0 {
        return shot_err_list(vec![
            "error: empty_crop: crop rect is empty/outside the capture".to_string(),
        ]);
    }
    if (bx0, by0, bx1, by1) != (0, 0, img.w as usize, img.h as usize) {
        let cw = bx1 - bx0;
        let ch = by1 - by0;
        let mut px = vec![0u8; cw * ch * 3];
        for y in 0..ch {
            let s = ((by0 + y) * img.w as usize + bx0) * 3;
            let d = y * cw * 3;
            px[d..d + cw * 3].copy_from_slice(&img.px[s..s + cw * 3]);
        }
        img = Img {
            w: cw as i32,
            h: ch as i32,
            px,
        };
    }
    let (sw, sh) = (img.w, img.h);
    let blank_check = crate::cap::blank_check_json(crate::cap::max_channel_of(&img));
    let (data, iw, ih, scale, f, q) = match finalize(img, a.max_px, &a.fmt, a.quality, a.grid) {
        Ok(v) => v,
        Err(e) => return shot_err_list(vec![e]),
    };
    let out_obj: Option<Map<String, Value>> = match a.out.as_deref() {
        None => None,
        Some(path) => match crate::cap::write_bytes_out(path, &data, a.overwrite) {
            Ok(()) => Some(crate::cap::out_object(path, data.len(), &f)),
            Err(e) => return shot_err_list(vec![e]),
        },
    };
    let mut cmap = Map::new();
    let mut im = Map::new();
    im.insert("w".to_string(), Value::from(iw));
    im.insert("h".to_string(), Value::from(ih));
    im.insert("format".to_string(), Value::from(f.clone()));
    im.insert(
        "quality".to_string(),
        if f == "jpeg" {
            Value::from(q)
        } else {
            Value::Null
        },
    );
    im.insert("grid".to_string(), Value::from(a.grid));
    cmap.insert("image".to_string(), Value::from(im));
    let mut src = Map::new();
    src.insert("x".to_string(), Value::from(cx0));
    src.insert("y".to_string(), Value::from(cy0));
    src.insert("w".to_string(), Value::from(sw as i64));
    src.insert("h".to_string(), Value::from(sh as i64));
    src.insert("kind".to_string(), Value::from(kind));
    cmap.insert("source".to_string(), Value::from(src));
    cmap.insert("scale".to_string(), Value::from(scale));
    cmap.insert(
        "monitors".to_string(),
        Value::from(cmaps_monitors(n_mon, (vx, vy, vr, vb), &mons)),
    );
    let mut cur = Map::new();
    cur.insert("x".to_string(), Value::from(curx));
    cur.insert("y".to_string(), Value::from(cury));
    cmap.insert("cursor".to_string(), Value::from(cur));
    let mut capt = Map::new();
    capt.insert("backend".to_string(), Value::from(backend));
    capt.insert("ms".to_string(), Value::from(py_round_n(cap_ms, 3)));
    capt.insert("blank_check".to_string(), Value::from(blank_check));
    if let Some(n) = note {
        capt.insert("note".to_string(), Value::from(n));
    }
    cmap.insert("capture".to_string(), Value::from(capt));
    let mut cur1 = POINT { x: 0, y: 0 };
    let cur_after = unsafe {
        if GetCursorPos(&mut cur1) != 0 {
            (cur1.x as i64, cur1.y as i64)
        } else {
            (-1, -1)
        }
    };
    cmap.insert(
        "foregroundUnchanged".to_string(),
        Value::from(foreground_window() as i64 == fg_before),
    );
    cmap.insert(
        "cursorUnchanged".to_string(),
        Value::from(cur_after == cur_before),
    );
    cmap.insert("formula".to_string(), Value::from(FORMULA));
    let warnings = warnings_of(a.quality, q, &f);
    if !warnings.is_empty() {
        cmap.insert("warnings".to_string(), Value::from(warnings));
    }
    if let Some(o) = out_obj {
        cmap.insert("out".to_string(), Value::from(o));
    }
    let mime = if f == "png" {
        "image/png"
    } else {
        "image/jpeg"
    };
    let blocks = vec![
        image_block(
            &base64::engine::general_purpose::STANDARD.encode(&data),
            mime,
        ),
        text_block(&crate::py_dumps(&Value::Object(cmap.clone()))),
    ];
    screenshot_ok(&blocks, &Value::Object(cmap))
}

pub fn dispatch_screenshot(a: &ShotArgs) -> String {
    let has_element = a.element.as_deref().is_some_and(|s| !s.trim().is_empty());
    if has_element && a.window.is_none() && a.target.is_none() {
        return shot_err_list(vec![
            "error: bad_window: element needs window or target".to_string(),
        ]);
    }
    let has_fp = a.expect_fp.as_deref().is_some_and(|s| !s.trim().is_empty());
    if has_fp && !has_element {
        return shot_err_list(vec![
            "error: bad_target: expect_fp needs element".to_string()
        ]);
    }
    if a.window.is_some() || a.target.is_some() {
        screenshot_window(a)
    } else if a.region.is_some() {
        screenshot_desktop(a)
    } else {
        shot_err_list(vec![
            "error: bad_region: screenshot needs window/target or region".to_string(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revalidate_locked_refuses_a_dead_lock() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        let spec = crate::target::TargetSpec::parse(&serde_json::json!({"hwnd": hwnd})).unwrap();
        let lock = crate::target::lock(&spec).expect("fresh fixture locks");
        assert!(revalidate_locked(&Some(lock.clone())).is_ok());
        drop(f);
        let e = revalidate_locked(&Some(lock)).expect_err("dead lock must be refused");
        assert!(
            e.starts_with("target_gone"),
            "typed refusal expected, got: {e}"
        );
        assert!(
            revalidate_locked(&None).is_ok(),
            "no lock = legacy path, no-op"
        );
    }

    #[test]
    fn revalidate_runs_before_capture_and_before_the_element_walk() {
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/screen.rs"))
            .expect("screen.rs readable");
        let call = "if let Err(e) = revalidate_locked(&locked)";
        let cap = src.find("capture_window(hwnd").expect("capture call");
        let rev_cap = src.find(call).expect("capture-path revalidate");
        assert!(
            rev_cap < cap,
            "revalidate_locked must precede capture_window on the path"
        );
        let walk = src.find("locate_element(hwnd").expect("element read");
        let rev_walk = src[..walk].rfind(call).expect("element-path revalidate");
        assert!(
            rev_walk < walk,
            "revalidate_locked must precede locate_element on the path"
        );
    }

    #[test]
    fn element_crop_brackets_locate_with_the_capture_origin() {
        let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/screen.rs"))
            .expect("screen.rs readable");
        let locate = src.find("locate_element(hwnd").expect("element locate");
        let pre = src[..locate].rfind("dwm_rect(hwnd)").expect("pre-locate origin read");
        let post = locate + src[locate..].find("dwm_rect(hwnd)").expect("post-locate origin read");
        assert!(
            pre < locate && post > locate,
            "the capture origin must be checked around locate: pre={pre} locate={locate} post={post}"
        );
    }

    #[test]
    fn window_selector_uses_the_target_lock() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        drop(f);
        let out = screenshot_window(&ShotArgs {
            display: -1,
            region: None,
            window: Some(format!("hwnd:{hwnd}")),
            max_px: Some(320),
            fmt: "png".to_string(),
            quality: Some(80),
            grid: false,
            allow_crop_fallback: false,
            target: None,
            out: None,
            overwrite: false,
            element: None,
            expect_fp: None,
        });
        assert!(
            out.contains("target_gone"),
            "window: must route through the target lock, got: {out}"
        );
        assert!(
            !out.contains("bad_window"),
            "the bare-handle legacy path must be gone, got: {out}"
        );
    }

    #[test]
    fn screenshot_target_gone_is_typed() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        drop(f);
        let out = screenshot_window(&ShotArgs {
            display: -1,
            region: None,
            window: None,
            max_px: Some(320),
            fmt: "png".to_string(),
            quality: Some(80),
            grid: false,
            allow_crop_fallback: false,
            target: Some(serde_json::json!({"hwnd": hwnd})),
            out: None,
            overwrite: false,
            element: None,
            expect_fp: None,
        });
        assert!(
            out.contains("target_gone"),
            "expected target_gone, got: {out}"
        );
    }

    fn shot_payload(out: &str) -> Value {
        let v: Value = serde_json::from_str(out).expect("screenshot result is JSON");
        v.get("structuredContent")
            .cloned()
            .expect("screenshot carries structuredContent")
    }

    fn window_args(hwnd: i64) -> ShotArgs {
        ShotArgs {
            display: -1,
            region: None,
            window: None,
            max_px: Some(320),
            fmt: "png".to_string(),
            quality: Some(80),
            grid: false,
            allow_crop_fallback: false,
            target: Some(serde_json::json!({ "hwnd": hwnd })),
            out: None,
            overwrite: false,
            element: None,
            expect_fp: None,
        }
    }

    #[test]
    fn screenshot_element_crop_matches_the_element_rect() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        if let Ok(ms) = std::env::var("PUPPET_HOLD_MS") {
            let ms: u64 = ms.parse().unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        let hwnd = f.hwnd_i64();
        let model = crate::shot::element_model(f.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
        let entry = model.entries.first().expect("fixture has elements").clone();
        let path = entry
            .get("path")
            .and_then(|v| v.as_str())
            .expect("path")
            .to_string();
        let fp = entry
            .get("fp")
            .and_then(|v| v.as_str())
            .expect("fp")
            .to_string();
        let rect: Vec<i64> = entry
            .get("rect")
            .and_then(|v| v.as_array())
            .expect("rect")
            .iter()
            .map(|v| v.as_i64().expect("int edge"))
            .collect();
        let out = screenshot_window(&ShotArgs {
            element: Some(format!("{hwnd}.{path}")),
            expect_fp: Some(fp.clone()),
            ..window_args(hwnd)
        });
        let p = shot_payload(&out);
        assert_eq!(p["source"]["kind"], Value::from("element"));
        assert_eq!(p["element"]["path"], Value::from(path.clone()));
        assert_eq!(p["element"]["fp"], Value::from(fp.clone()));
        assert_eq!(p["element"]["fp_matched"], Value::from(true));
        assert_eq!(p["source"]["w"], Value::from(rect[2].max(0)));
        assert_eq!(p["source"]["h"], Value::from(rect[3].max(0)));
        let stale = screenshot_window(&ShotArgs {
            element: Some(format!("path:{path}")),
            expect_fp: Some("0".repeat(16)),
            ..window_args(hwnd)
        });
        assert!(stale.contains("stale_ref"), "want stale_ref, got: {stale}");
        let both = screenshot_window(&ShotArgs {
            region: Some(vec![
                Value::from(0),
                Value::from(0),
                Value::from(10),
                Value::from(10),
            ]),
            element: Some(path),
            ..window_args(hwnd)
        });
        assert!(
            both.contains("bad_region"),
            "region+element must refuse, got: {both}"
        );
        let orphan = dispatch_screenshot(&ShotArgs {
            target: None,
            region: Some(vec![
                Value::from(0),
                Value::from(0),
                Value::from(10),
                Value::from(10),
            ]),
            element: Some("0".to_string()),
            ..window_args(hwnd)
        });
        assert!(
            orphan.contains("bad_window"),
            "element without a window must refuse, got: {orphan}"
        );
        let fp_only = dispatch_screenshot(&ShotArgs {
            element: None,
            expect_fp: Some("abc".to_string()),
            ..window_args(hwnd)
        });
        assert!(
            fp_only.contains("bad_target"),
            "expect_fp without element must refuse, got: {fp_only}"
        );
    }

    fn two_mons() -> Vec<[i32; 4]> {
        vec![[0, 0, 1920, 1080], [1920, 0, 3840, 1080]]
    }

    #[test]
    fn monitor_block_carries_per_monitor_rects() {
        let rects = two_mons();
        let o = cmaps_monitors(2, (0, 0, 3840, 1080), &rects);
        assert_eq!(o.get("count"), Some(&Value::from(2)));
        assert_eq!(
            o.get("origin"),
            Some(&serde_json::json!([0, 0])),
            "origin is the virtual-desktop top-left"
        );
        assert_eq!(
            o.get("virtual"),
            Some(&serde_json::json!([0, 0, 3840, 1080]))
        );
        let got: Vec<Vec<i64>> = o["rects"]
            .as_array()
            .expect("monitors.rects")
            .iter()
            .map(|r| {
                r.as_array()
                    .expect("rect array")
                    .iter()
                    .map(|v| v.as_i64().expect("int edge"))
                    .collect()
            })
            .collect();
        let want: Vec<Vec<i64>> = rects
            .iter()
            .map(|r| vec![r[0] as i64, r[1] as i64, r[2] as i64, r[3] as i64])
            .collect();
        assert_eq!(
            got, want,
            "monitors.rects must mirror cursor.screens: [l,t,r,b] per monitor"
        );
    }

    #[test]
    fn display_zero_selects_first_monitor() {
        assert_eq!(monitor_rect(&two_mons(), 0).unwrap(), [0, 0, 1920, 1080]);
    }

    #[test]
    fn display_one_selects_second_monitor() {
        assert_eq!(monitor_rect(&two_mons(), 1).unwrap(), [1920, 0, 3840, 1080]);
    }

    #[test]
    fn display_out_of_range_rejected() {
        assert!(monitor_rect(&two_mons(), 2).is_err());
        assert!(monitor_rect(&two_mons(), -1).is_err());
        assert!(monitor_rect(&[[0, 0, 1920, 1080]], 0).is_ok());
    }

    #[test]
    fn overflow_region_elem_rejected_with_shared_error() {
        let v = serde_json::json!("9223372036854775808"); // i64::MAX + 1
        assert!(crate::is_int_overflow(&v));
        let region = Some(vec![
            Value::from(0),
            Value::from(0),
            v.clone(),
            Value::from(100),
        ]);
        let err = parse_region(&region).expect_err("MAX+1 region must be rejected");
        assert_eq!(err, crate::int_overflow_err(&v));
    }

    #[test]
    fn overflow_region_u64_rejected_with_shared_error() {
        let v = Value::from(u64::MAX);
        assert!(crate::is_int_overflow(&v));
        let region = Some(vec![
            Value::from(0),
            Value::from(0),
            v.clone(),
            Value::from(10),
        ]);
        let err = parse_region(&region).expect_err("u64::MAX region must be rejected");
        assert_eq!(err, crate::int_overflow_err(&v));
    }

    #[test]
    fn overflow_region_float_rejected_with_shared_error() {
        let v = serde_json::json!(1e19);
        assert!(crate::is_int_overflow(&v));
        let region = Some(vec![
            Value::from(0),
            Value::from(0),
            v.clone(),
            Value::from(10),
        ]);
        let err = parse_region(&region).expect_err("1e19 region must be rejected");
        assert_eq!(err, crate::int_overflow_err(&v));
    }
}
