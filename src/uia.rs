//! UIA element backend (puppet.py:1097-1201, 1391-1439).
//!
//! RawViewWalker walk mirroring `uiautomation` (which binds
//! `ViewWalker = IUIAutomation.RawViewWalker`), plus Invoke/SelectionItem/
//! Toggle activation. Enumeration is read-only (no focus/input) and is the
//! parity surface. Activation paths are implemented for live use and marked
//! `unconfirmed: activation needs owner permission` - never exercised by the
//! headless parity harness, which uses `dry_run` resolution only.
//!
//! Raw COM notes (windows-sys has no UIA interface definitions, only GUID and
//! pattern-ID constants): every call below dispatches through an explicit
//! vtable slot. Slot indices are taken verbatim from the `windows` 0.58
//! generated `_Vtbl` structs (the crate this file migrates from):
//! IUnknown = QueryInterface(0), AddRef(1), Release(2);
//! IUIAutomation: ElementFromHandle(6), RawViewWalker(16);
//! IUIAutomationTreeWalker: GetParentElement(3), GetFirstChildElement(4),
//! GetNextSiblingElement(6); IUIAutomationElement: GetCurrentPattern(16),
//! CurrentControlType(21), CurrentName(23), CurrentAutomationId(29),
//! CurrentBoundingRectangle(43); Invoke/Select/Toggle patterns: method(3).
//! ExpandCollapse: Expand(3), Collapse(4), CurrentExpandCollapseState(5).
//! RangeValue: SetValue(f64)(3), CurrentValue(4), CurrentIsReadOnly(5),
//! CurrentMaximum(6), CurrentMinimum(7). TextPattern: DocumentRange(7);
//! TextRange.GetText(maxLen, out BSTR)(12). Slot indices taken verbatim
//! from the `windows` 0.61 generated `_Vtbl` structs.
//! IIDs are the `define_interface!` GUIDs from the same source.
//! Error text uses `crate::hr_text`, which replicates `windows::core::Error`'s
//! Display (`"{message} (0x{HR:08X})"`) via the identical FormatMessage call.

use crate::ELEMENT_CAP;
use serde_json::{Map, Value};
use std::ffi::c_void;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{SysAllocStringLen, SysFreeString, HWND, RECT};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows_sys::Win32::UI::Accessibility::{
    CUIAutomation, UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_RangeValuePatternId,
    UIA_SelectionItemPatternId, UIA_TextPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
};

const IID_IUIAUTOMATION: GUID = GUID::from_u128(0x30cbe57d_d9d0_452a_ab13_7ac5ac4825ee);
const IID_INVOKE_PATTERN: GUID = GUID::from_u128(0xfb377fbe_8ea6_46d5_9c73_6499642d3059);
const IID_SELECTIONITEM_PATTERN: GUID = GUID::from_u128(0xa8efa66a_0fda_421a_9194_38021f3578ea);
const IID_TOGGLE_PATTERN: GUID = GUID::from_u128(0x94cf8058_9b8d_4ab9_8bfd_4cd0a33c8c70);
const IID_VALUE_PATTERN: GUID = GUID::from_u128(0xa94cd8b1_0844_4cd6_9d2d_640537ab39e9);
const IID_EXPANDCOLLAPSE_PATTERN: GUID = GUID::from_u128(0x619be086_1f4e_4ee4_bafa_210128738730);
const IID_RANGEVALUE_PATTERN: GUID = GUID::from_u128(0x59213f4f_7346_49e5_b120_80555987a148);
const IID_TEXT_PATTERN: GUID = GUID::from_u128(0x32eba289_3583_42c9_9c59_3b6d9a1e9b6a);

const IDX_QI: usize = 0;
const IDX_ADDREF: usize = 1;
const IDX_RELEASE: usize = 2;
const IDX_ELEMENT_FROM_HANDLE: usize = 6;
const IDX_RAW_VIEW_WALKER: usize = 16;
const IDX_FIRST_CHILD: usize = 4;
const IDX_NEXT_SIBLING: usize = 6;
const IDX_GET_PATTERN: usize = 16;
const IDX_CONTROL_TYPE: usize = 21;
const IDX_NAME: usize = 23;
const IDX_AUTOMATION_ID: usize = 29;
const IDX_BOUNDING_RECT: usize = 43;
const IDX_PATTERN_FIRE: usize = 3;
const IDX_VALUE_SET: usize = 3;
const IDX_VALUE_IS_READONLY: usize = 5;
const IDX_EXPAND: usize = 3;
const IDX_COLLAPSE: usize = 4;
const IDX_CURRENT_EXPANDCOLLAPSE_STATE: usize = 5;
const IDX_RANGE_SET_VALUE: usize = 3;
const IDX_RANGE_VALUE: usize = 4;
const IDX_RANGE_IS_READONLY: usize = 5;
const IDX_RANGE_MAXIMUM: usize = 6;
const IDX_RANGE_MINIMUM: usize = 7;
const IDX_TEXT_DOCUMENT_RANGE: usize = 7;
const IDX_TEXTRANGE_GET_TEXT: usize = 12;
const IDX_CURRENT_IS_ENABLED: usize = 28;

struct Iface(*mut c_void);

fn adopt_out(out: *mut c_void, hr: HRESULT) -> Result<Iface, HRESULT> {
    if hr == 0 && !out.is_null() {
        Ok(Iface(out))
    } else {
        Err(hr)
    }
}

impl Iface {
    unsafe fn adopt(p: *mut c_void) -> Option<Self> {
        if p.is_null() {
            None
        } else {
            Some(Self(p))
        }
    }

    unsafe fn slot<F: Copy>(&self, index: usize) -> F {
        let vtbl = *(self.0 as *mut *const F);
        *vtbl.add(index)
    }

    unsafe fn query(&self, iid: &GUID) -> Result<Self, HRESULT> {
        type QI = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        let f: QI = self.slot(IDX_QI);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(self.0, iid, &mut out);
        adopt_out(out, hr)
    }
}

impl Clone for Iface {
    fn clone(&self) -> Self {
        unsafe {
            type AR = unsafe extern "system" fn(*mut c_void) -> u32;
            let f: AR = self.slot(IDX_ADDREF);
            f(self.0);
        }
        Self(self.0)
    }
}

impl Drop for Iface {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                type Rel = unsafe extern "system" fn(*mut c_void) -> u32;
                let f: Rel = self.slot(IDX_RELEASE);
                f(self.0);
            }
        }
    }
}

pub(crate) fn ensure_com() {
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
    }
}

fn automation() -> Result<Iface, String> {
    ensure_com();
    unsafe {
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CUIAutomation,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IUIAUTOMATION,
            &mut out,
        );
        if hr == 0 {
            Iface::adopt(out)
                .ok_or_else(|| format!("UIA CoCreateInstance failed: {}", crate::hr_text(hr)))
        } else {
            Err(format!(
                "UIA CoCreateInstance failed: {}",
                crate::hr_text(hr)
            ))
        }
    }
}

/// Import-check analogue of puppet.py `_uia_available` (no window touched).
pub fn uia_available() -> bool {
    automation().is_ok()
}

fn element_from_handle(auto: &Iface, hwnd: HWND) -> Result<Iface, HRESULT> {
    unsafe {
        type Efh = unsafe extern "system" fn(*mut c_void, HWND, *mut *mut c_void) -> HRESULT;
        let f: Efh = auto.slot(IDX_ELEMENT_FROM_HANDLE);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(auto.0, hwnd, &mut out);
        adopt_out(out, hr)
    }
}

fn raw_view_walker(auto: &Iface) -> Result<Iface, HRESULT> {
    unsafe {
        type Rvw = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
        let f: Rvw = auto.slot(IDX_RAW_VIEW_WALKER);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(auto.0, &mut out);
        adopt_out(out, hr)
    }
}

fn walker_child(walker: &Iface, index: usize, el: &Iface) -> Result<Iface, HRESULT> {
    unsafe {
        type WC = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
        let f: WC = walker.slot(index);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(walker.0, el.0, &mut out);
        adopt_out(out, hr)
    }
}

fn el_bstr(el: &Iface, index: usize) -> String {
    unsafe {
        type GB = unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HRESULT;
        let f: GB = el.slot(index);
        let mut out: *mut u16 = std::ptr::null_mut();
        if f(el.0, &mut out) != 0 || out.is_null() {
            return String::new();
        }
        let len = *((out as *const u8).sub(4) as *const u32) as usize / 2;
        let slice = std::slice::from_raw_parts(out, len);
        let s = String::from_utf16_lossy(slice);
        SysFreeString(out);
        s
    }
}

fn el_rect(el: &Iface) -> Vec<i64> {
    unsafe {
        type GR = unsafe extern "system" fn(*mut c_void, *mut RECT) -> HRESULT;
        let f: GR = el.slot(IDX_BOUNDING_RECT);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if f(el.0, &mut rc) != 0 {
            return vec![0, 0, 0, 0];
        }
        vec![
            rc.left as i64,
            rc.top as i64,
            (rc.right - rc.left) as i64,
            (rc.bottom - rc.top) as i64,
        ]
    }
}

fn el_control_type(el: &Iface) -> Option<i32> {
    unsafe {
        type Gct = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: Gct = el.slot(IDX_CONTROL_TYPE);
        let mut ct: i32 = 0;
        if f(el.0, &mut ct) != 0 {
            None
        } else {
            Some(ct)
        }
    }
}

fn el_get_pattern(el: &Iface, pattern_id: i32) -> Result<Iface, HRESULT> {
    unsafe {
        type GP = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT;
        let f: GP = el.slot(IDX_GET_PATTERN);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(el.0, pattern_id, &mut out);
        adopt_out(out, hr)
    }
}

fn fire_pattern(pat: &Iface) -> HRESULT {
    unsafe {
        type Fire = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        let f: Fire = pat.slot(IDX_PATTERN_FIRE);
        f(pat.0)
    }
}

fn value_set(pat: &Iface, text: &str) -> HRESULT {
    unsafe {
        type SetV = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
        let f: SetV = pat.slot(IDX_VALUE_SET);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let bstr: *const u16 = if wide.is_empty() {
            std::ptr::null()
        } else {
            SysAllocStringLen(wide.as_ptr(), wide.len() as u32)
        };
        if !wide.is_empty() && bstr.is_null() {
            return -2147024882; // E_OUTOFMEMORY
        }
        let hr = f(pat.0, bstr);
        if !bstr.is_null() {
            SysFreeString(bstr);
        }
        hr
    }
}

fn value_is_readonly(pat: &Iface) -> Option<bool> {
    unsafe {
        type Gir = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: Gir = pat.slot(IDX_VALUE_IS_READONLY);
        let mut v: i32 = 0;
        if f(pat.0, &mut v) != 0 {
            None
        } else {
            Some(v != 0)
        }
    }
}

fn expand_fire(pat: &Iface, expand: bool) -> HRESULT {
    unsafe {
        type Fire = unsafe extern "system" fn(*mut c_void) -> HRESULT;
        let f: Fire = pat.slot(if expand { IDX_EXPAND } else { IDX_COLLAPSE });
        f(pat.0)
    }
}

fn expand_state_raw(pat: &Iface) -> Result<i32, HRESULT> {
    unsafe {
        type Ges = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: Ges = pat.slot(IDX_CURRENT_EXPANDCOLLAPSE_STATE);
        let mut v: i32 = -1;
        let hr = f(pat.0, &mut v);
        if hr != 0 {
            Err(hr)
        } else {
            Ok(v)
        }
    }
}

/// Human name for an ExpandCollapseState value (windows 0.61 numbering).
pub fn expand_state_name(state: i32) -> &'static str {
    match state {
        0 => "Collapsed",
        1 => "Expanded",
        2 => "PartiallyExpanded",
        3 => "LeafNode",
        _ => "Unknown",
    }
}

fn range_set(pat: &Iface, value: f64) -> HRESULT {
    unsafe {
        type SetV = unsafe extern "system" fn(*mut c_void, f64) -> HRESULT;
        let f: SetV = pat.slot(IDX_RANGE_SET_VALUE);
        f(pat.0, value)
    }
}

fn range_f64(pat: &Iface, index: usize) -> Result<f64, HRESULT> {
    unsafe {
        type G = unsafe extern "system" fn(*mut c_void, *mut f64) -> HRESULT;
        let f: G = pat.slot(index);
        let mut v: f64 = 0.0;
        let hr = f(pat.0, &mut v);
        if hr != 0 {
            Err(hr)
        } else {
            Ok(v)
        }
    }
}

fn range_is_readonly(pat: &Iface) -> Option<bool> {
    unsafe {
        type Gir = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: Gir = pat.slot(IDX_RANGE_IS_READONLY);
        let mut v: i32 = 0;
        if f(pat.0, &mut v) != 0 {
            None
        } else {
            Some(v != 0)
        }
    }
}

/// Pure RangeValue argument check: numeric, finite, within [min, max].
/// Typed errors name the bound, mirroring the scroll clamp style.
pub fn parse_range_value(text: &str, min: f64, max: f64) -> Result<f64, String> {
    let t = text.trim();
    let v: f64 = t
        .parse()
        .map_err(|_| format!("range value {text:?} is not a number (want {min}..{max})"))?;
    if !v.is_finite() {
        return Err(format!(
            "range value {text:?} is not finite (want {min}..{max})"
        ));
    }
    if v < min || v > max {
        return Err(format!("range value {v} out of range {min}..{max}"));
    }
    Ok(v)
}

fn text_document_range(pat: &Iface) -> Result<Iface, HRESULT> {
    unsafe {
        type Dr = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
        let f: Dr = pat.slot(IDX_TEXT_DOCUMENT_RANGE);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(pat.0, &mut out);
        adopt_out(out, hr)
    }
}

fn text_range_get_text(range: &Iface) -> Result<String, HRESULT> {
    unsafe {
        type Gt = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> HRESULT;
        let f: Gt = range.slot(IDX_TEXTRANGE_GET_TEXT);
        let mut out: *mut c_void = std::ptr::null_mut();
        let hr = f(range.0, -1, &mut out);
        if hr != 0 {
            return Err(hr);
        }
        if out.is_null() {
            return Ok(String::new());
        }
        let nbytes = *(out as *const u32).offset(-1) as usize;
        let units = std::slice::from_raw_parts(out as *const u16, nbytes / 2);
        let s = String::from_utf16_lossy(units);
        SysFreeString(out as *const u16);
        Ok(s)
    }
}

fn control_type_name(ct: i32) -> Option<&'static str> {
    Some(match ct {
        50040 => "AppBarControl",
        50000 => "ButtonControl",
        50001 => "CalendarControl",
        50002 => "CheckBoxControl",
        50003 => "ComboBoxControl",
        50025 => "CustomControl",
        50028 => "DataGridControl",
        50029 => "DataItemControl",
        50030 => "DocumentControl",
        50004 => "EditControl",
        50026 => "GroupControl",
        50034 => "HeaderControl",
        50035 => "HeaderItemControl",
        50005 => "HyperlinkControl",
        50006 => "ImageControl",
        50008 => "ListControl",
        50007 => "ListItemControl",
        50010 => "MenuBarControl",
        50009 => "MenuControl",
        50011 => "MenuItemControl",
        50033 => "PaneControl",
        50012 => "ProgressBarControl",
        50013 => "RadioButtonControl",
        50014 => "ScrollBarControl",
        50039 => "SemanticZoomControl",
        50038 => "SeparatorControl",
        50015 => "SliderControl",
        50016 => "SpinnerControl",
        50031 => "SplitButtonControl",
        50017 => "StatusBarControl",
        50018 => "TabControl",
        50019 => "TabItemControl",
        50036 => "TableControl",
        50020 => "TextControl",
        50027 => "ThumbControl",
        50037 => "TitleBarControl",
        50021 => "ToolBarControl",
        50022 => "ToolTipControl",
        50023 => "TreeControl",
        50024 => "TreeItemControl",
        50032 => "WindowControl",
        _ => return None,
    })
}

fn raw_children(walker: &Iface, el: &Iface) -> Vec<Iface> {
    let mut out = Vec::new();
    let first = match walker_child(walker, IDX_FIRST_CHILD, el) {
        Ok(e) => e,
        Err(_) => return out,
    };
    let mut cur = first;
    for _ in 0..100000 {
        let next = walker_child(walker, IDX_NEXT_SIBLING, &cur);
        out.push(cur);
        match next {
            Ok(nxt) => cur = nxt,
            Err(_) => break,
        }
    }
    out
}

fn el_name(el: &Iface) -> String {
    el_bstr(el, IDX_NAME)
}

fn el_aid(el: &Iface) -> String {
    el_bstr(el, IDX_AUTOMATION_ID)
}

fn el_invokable(el: &Iface) -> bool {
    // Each successful GetCurrentPattern hands back an owned IUnknown that is
    // released here (the windows build dropped its Result<IUnknown> the same
    // way); only the success bit is observed.
    el_get_pattern(el, UIA_InvokePatternId).is_ok()
        || el_get_pattern(el, UIA_SelectionItemPatternId).is_ok()
        || el_get_pattern(el, UIA_TogglePatternId).is_ok()
}

fn el_role(el: &Iface) -> String {
    let ct = el_control_type(el);
    let ctn = ct.and_then(control_type_name).unwrap_or("");
    let role = if ctn.ends_with("Control") && ctn.len() > "Control".len() {
        ctn[..ctn.len() - "Control".len()].to_string()
    } else if let Some(id) = ct {
        id.to_string()
    } else {
        ctn.to_string()
    };
    if role.is_empty() {
        "Unknown".to_string()
    } else {
        role
    }
}

fn el_identity_fp(el: &Iface) -> String {
    crate::shot::element_fp(&el_role(el), &el_name(el), &el_aid(el), el_invokable(el))
}

fn verify_identity(el: &Iface, expect_fp: &str, path: &str) -> Result<(), String> {
    let now = el_identity_fp(el);
    if now == expect_fp {
        return Ok(());
    }
    Err(crate::shot::stale_ref_text(path, expect_fp, &now))
}

#[cfg(test)]
pub(crate) static BETWEEN_RESOLVE_AND_VERIFY: std::sync::Mutex<Option<fn()>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn between_resolve_and_verify() {
    let hook = *BETWEEN_RESOLVE_AND_VERIFY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(not(test))]
fn between_resolve_and_verify() {}

struct Walk {
    entries: Vec<Map<String, Value>>,
    pager: Pager,
    depth_capped: bool,
    win: i64,
    walker: Iface,
    max_depth: i64,
}

pub(crate) struct Pager {
    pub(crate) offset: usize,
    pub(crate) cap: usize,
    pub(crate) seen: usize,
    pub(crate) collected: usize,
    pub(crate) truncated: bool,
    pub(crate) finished: bool,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(crate) enum PageAction {
    Skip,
    Collect,
    Stop,
}

impl Pager {
    pub(crate) fn new(offset: usize, cap: usize) -> Self {
        Pager {
            offset,
            cap,
            seen: 0,
            collected: 0,
            truncated: false,
            finished: false,
        }
    }

    pub(crate) fn observe(&mut self, accepted: bool) -> PageAction {
        if !accepted || self.finished {
            return PageAction::Skip;
        }
        self.seen += 1;
        if self.seen <= self.offset {
            return PageAction::Skip;
        }
        if self.collected < self.cap {
            self.collected += 1;
            if self.collected >= self.cap {
                self.truncated = true;
            }
            return PageAction::Collect;
        }
        self.truncated = true;
        self.finished = true;
        PageAction::Stop
    }
}

impl Walk {
    fn walk(&mut self, el: &Iface, path: &str, depth: i64) {
        if self.pager.finished {
            return;
        }
        let kids = raw_children(&self.walker, el);
        for (i, k) in kids.iter().enumerate() {
            if self.pager.finished {
                return;
            }
            let p = if path.is_empty() {
                i.to_string()
            } else {
                format!("{path}.{i}")
            };
            let name = el_name(k);
            let aid = el_aid(k);
            let role = el_role(k);
            let inv = el_invokable(k);
            match self
                .pager
                .observe(!name.is_empty() || !aid.is_empty() || inv)
            {
                PageAction::Skip => {}
                PageAction::Collect => {
                    let rect = el_rect(k);
                    let offscreen = rect[2] <= 0 || rect[3] <= 0;
                    let mut e = Map::new();
                    e.insert("win".to_string(), Value::from(self.win));
                    e.insert("role".to_string(), Value::from(role.clone()));
                    e.insert("name".to_string(), Value::from(name.clone()));
                    e.insert("auto_id".to_string(), Value::from(aid.clone()));
                    e.insert(
                        "rect".to_string(),
                        Value::from(rect.iter().map(|v| Value::from(*v)).collect::<Vec<_>>()),
                    );
                    e.insert("invokable".to_string(), Value::from(inv));
                    e.insert("offscreen".to_string(), Value::from(offscreen));
                    e.insert("path".to_string(), Value::from(p.clone()));
                    e.insert(
                        "ref".to_string(),
                        Value::from(format!("{}.{}", self.win, p)),
                    );
                    e.insert(
                        "fp".to_string(),
                        Value::from(crate::shot::element_fp(&role, &name, &aid, inv)),
                    );
                    self.entries.push(e);
                }
                PageAction::Stop => {
                    return;
                }
            }
            if depth < self.max_depth {
                self.walk(k, &p, depth + 1);
            } else {
                let sub = raw_children(&self.walker, k);
                if !sub.is_empty() {
                    self.pager.truncated = true;
                    self.depth_capped = true;
                }
            }
        }
    }
}

pub struct UiaPage {
    pub entries: Vec<Map<String, Value>>,
    pub truncated: bool,
    pub depth_capped: bool,
    pub next_offset: Option<usize>,
    pub listed: usize,
    pub matched: usize,
}

/// Depth-first UIA walk of hwnd's subtree (puppet.py:1097-1201).
/// Returns (entries, truncated, depth_capped, next_offset); raises (Err)
/// when UIA is unusable, with the `UIA ControlFromHandle failed:` prefix.
/// `max_depth` bounds recursion (the applied depth limit, reported back as
/// `depth_limit`); `offset` skips that many accepted entries for paging.
/// `next_offset` is Some(offset + returned) only when more accepted entries
/// remain past the returned 200-entry page.
struct WalkCache {
    hwnd: i64,
    depth: i64,
    at: Instant,
    entries: Vec<Map<String, Value>>,
    depth_capped: bool,
}

static WALK_CACHE: LazyLock<Mutex<Option<WalkCache>>> = LazyLock::new(|| Mutex::new(None));

fn page_from_walk(
    all: &[Map<String, Value>],
    depth_capped: bool,
    offset: usize,
    filters: &crate::shot::ElementFilters,
) -> UiaPage {
    let (entries, matched, more) = crate::shot::filtered_page(all, filters, offset, ELEMENT_CAP);
    UiaPage {
        truncated: more,
        next_offset: if more {
            Some(offset + entries.len())
        } else {
            None
        },
        entries,
        depth_capped,
        listed: all.len(),
        matched,
    }
}

pub fn uia_element_list(
    hwnd: HWND,
    max_depth: i64,
    offset: usize,
    filters: &crate::shot::ElementFilters,
) -> Result<UiaPage, String> {
    let h = hwnd as i64;
    if offset > 0 {
        let cache = WALK_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = cache.as_ref() {
            if c.hwnd == h && c.depth == max_depth && c.at.elapsed() <= Duration::from_secs(5) {
                return Ok(page_from_walk(&c.entries, c.depth_capped, offset, filters));
            }
        }
    }
    let result = crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_element_list",
        move || uia_element_list_inner(h as HWND, max_depth),
    )?;
    let (entries, depth_capped) = result?;
    *WALK_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(WalkCache {
        hwnd: h,
        depth: max_depth,
        at: Instant::now(),
        entries: entries.clone(),
        depth_capped,
    });
    Ok(page_from_walk(&entries, depth_capped, offset, filters))
}

pub fn uia_element_spot(
    hwnd: HWND,
    path: &str,
) -> Result<Option<crate::shot::ElementSpot>, String> {
    let h = hwnd as i64;
    let p = path.to_string();
    crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_element_spot",
        move || uia_element_spot_inner(h as HWND, &p),
    )?
}

fn uia_element_spot_inner(
    hwnd: HWND,
    path: &str,
) -> Result<Option<crate::shot::ElementSpot>, String> {
    let auto = automation()?;
    let root = element_from_handle(&auto, hwnd)
        .map_err(|hr| format!("UIA ControlFromHandle failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA RawViewWalker failed: {}", crate::hr_text(hr)))?;
    let el = match resolve_path_el(&walker, root, path) {
        Ok(el) => el,
        Err(e) if e.contains("went stale") => return Ok(None),
        Err(e) => return Err(e),
    };
    let fp_before = el_identity_fp(&el);
    let rect = el_rect(&el);
    let role = el_role(&el);
    let name = el_name(&el);
    let auto_id = el_aid(&el);
    let invokable = el_invokable(&el);
    let fp_after = el_identity_fp(&el);
    if fp_before != fp_after {
        return Err(crate::shot::stale_ref_race_text(
            path, &fp_before, &fp_after,
        ));
    }
    let rect_after = el_rect(&el);
    if rect != rect_after {
        return Err(crate::shot::stale_ref_moved_text(path, &rect, &rect_after));
    }
    Ok(Some(crate::shot::ElementSpot {
        backend: "uia".to_string(),
        fp: fp_after,
        rect,
        role,
        name,
        auto_id,
        invokable,
    }))
}

fn uia_element_list_inner(
    hwnd: HWND,
    max_depth: i64,
) -> Result<(Vec<Map<String, Value>>, bool), String> {
    let auto = automation()?;
    let root = element_from_handle(&auto, hwnd)
        .map_err(|hr| format!("UIA ControlFromHandle failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA RawViewWalker failed: {}", crate::hr_text(hr)))?;
    let win = hwnd as i64;
    let mut w = Walk {
        entries: Vec::new(),
        pager: Pager::new(0, usize::MAX / 2),
        depth_capped: false,
        win,
        walker,
        max_depth,
    };
    w.walk(&root, "", 0);
    Ok((w.entries, w.depth_capped))
}

/// UIA CurrentIsEnabled for the control at `path` (slot 28, same vtbl
/// provenance as above). Read-only: never activates or focuses. Err on any
/// COM failure; the caller treats that as transient and keeps polling.
/// Bounded like every other UIA entry point: a provider that never answers
/// its `IsEnabled` read returns the typed `uia_timeout` instead of wedging
/// the worker (the poll loop calls this many times).
pub fn uia_is_enabled(hwnd: HWND, path: &str) -> Result<bool, String> {
    let (h, p) = (hwnd as i64, path.to_string());
    crate::deadline::bound(crate::deadline::Family::Uia, "uia_is_enabled", move || {
        uia_is_enabled_inner(h as HWND, &p)
    })?
}

fn uia_is_enabled_inner(hwnd: HWND, path: &str) -> Result<bool, String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    unsafe {
        type GetEnabled = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: GetEnabled = el.slot(IDX_CURRENT_IS_ENABLED);
        let mut v: i32 = 0;
        let hr = f(el.0, &mut v);
        if hr != 0 {
            return Err(format!("UIA IsEnabled read failed: {}", crate::hr_text(hr)));
        }
        Ok(v != 0)
    }
}

/// The enabled bit AND the identity fingerprint of ONE resolved element, read
/// around one resolution. The fingerprint is read again after the enabled bit,
/// so a control replaced between the two reads is refused rather than answering
/// for the match.
pub fn uia_enabled_identity(hwnd: i64, path: &str) -> Result<(bool, String), String> {
    let p = path.to_string();
    crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_enabled_identity",
        move || uia_enabled_identity_inner(hwnd, &p),
    )?
}

fn uia_enabled_identity_inner(hwnd: i64, path: &str) -> Result<(bool, String), String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd as HWND)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    let fp = el_identity_fp(&el);
    let enabled = unsafe {
        type GetEnabled = unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT;
        let f: GetEnabled = el.slot(IDX_CURRENT_IS_ENABLED);
        let mut v: i32 = 0;
        let hr = f(el.0, &mut v);
        if hr != 0 {
            return Err(format!("UIA IsEnabled read failed: {}", crate::hr_text(hr)));
        }
        v != 0
    };
    let fp_after = el_identity_fp(&el);
    if fp != fp_after {
        return Err(crate::shot::stale_ref_race_text(path, &fp, &fp_after));
    }
    Ok((enabled, fp_after))
}

fn resolve_path_el(walker: &Iface, mut el: Iface, path: &str) -> Result<Iface, String> {
    if !path.is_empty() {
        for seg in path.split('.') {
            let kids = raw_children(walker, &el);
            let idx: i64 = match seg.trim().parse() {
                Ok(n) => n,
                Err(e) => return Err(format!("UIA resolve failed: {e}")),
            };
            if idx < 0 || idx >= kids.len() as i64 {
                return Err(format!(
                    "UIA path {} went stale (child {seg} missing)",
                    crate::py_repr_str(path)
                ));
            }
            let next = kids[idx as usize].clone();
            drop(el);
            el = next;
        }
    }
    Ok(el)
}

/// Fire Invoke/SelectionItem/Toggle on the UIA element at path
/// (puppet.py:1391-1439). No mouse, no focus change.
///
/// `expect_fp` is the fingerprint the caller verified against its snapshot:
/// the resolved element's own properties are re-read immediately before the
/// pattern call and again after the pattern is queried, and a mismatch refuses
/// with `stale_ref` instead of firing on whatever a re-render left at that
/// path. This narrows the check-then-act window; it cannot close it, because a
/// provider may still change the element between the last read and the call.
/// `unconfirmed: activation needs owner permission` - implemented but never
/// exercised by the headless parity harness.
fn pattern_settle() {
    for _ in 0..5 {
        if crate::cancel::cancelled() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn uia_activate(hwnd: i64, path: &str, expect_fp: &str) -> (bool, String, Option<String>) {
    let p = path.to_string();
    let f = expect_fp.to_string();
    match crate::deadline::bound(crate::deadline::Family::Uia, "uia_activate", move || {
        uia_activate_inner(hwnd, &p, &f)
    }) {
        Ok(r) => r,
        Err(e) => (false, String::new(), Some(e)),
    }
}

fn uia_activate_inner(hwnd: i64, path: &str, expect_fp: &str) -> (bool, String, Option<String>) {
    let auto = match automation() {
        Ok(a) => a,
        Err(e) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {e}")),
            )
        }
    };
    let el = match element_from_handle(&auto, hwnd as HWND) {
        Ok(e) => e,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let walker = match raw_view_walker(&auto) {
        Ok(w) => w,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let el = match resolve_path_el(&walker, el, path) {
        Ok(e) => e,
        Err(msg) => return (false, String::new(), Some(msg)),
    };
    between_resolve_and_verify();
    if let Err(msg) = verify_identity(&el, expect_fp, path) {
        return (false, String::new(), Some(msg));
    }
    if let Ok(unk) = el_get_pattern(&el, UIA_InvokePatternId) {
        match unsafe { unk.query(&IID_INVOKE_PATTERN) } {
            Ok(pat) => {
                if let Err(msg) = verify_identity(&el, expect_fp, path) {
                    return (false, "uia-invoke".to_string(), Some(msg));
                }
                if crate::cancel::cancelled() {
                    return (
                        false,
                        "uia-invoke".to_string(),
                        Some(crate::deadline::cancelled_text("uia-invoke")),
                    );
                }
                let hr = fire_pattern(&pat);
                if hr == 0 {
                    pattern_settle();
                    return (true, "uia-invoke".to_string(), None);
                }
                return (
                    false,
                    "uia-invoke".to_string(),
                    Some(format!(
                        "uia-invoke pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                );
            }
            Err(hr) => {
                return (
                    false,
                    "uia-invoke".to_string(),
                    Some(format!(
                        "uia-invoke pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                )
            }
        }
    }
    if let Ok(unk) = el_get_pattern(&el, UIA_SelectionItemPatternId) {
        match unsafe { unk.query(&IID_SELECTIONITEM_PATTERN) } {
            Ok(pat) => {
                if let Err(msg) = verify_identity(&el, expect_fp, path) {
                    return (false, "uia-select".to_string(), Some(msg));
                }
                if crate::cancel::cancelled() {
                    return (
                        false,
                        "uia-select".to_string(),
                        Some(crate::deadline::cancelled_text("uia-select")),
                    );
                }
                let hr = fire_pattern(&pat);
                if hr == 0 {
                    pattern_settle();
                    return (true, "uia-select".to_string(), None);
                }
                return (
                    false,
                    "uia-select".to_string(),
                    Some(format!(
                        "uia-select pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                );
            }
            Err(hr) => {
                return (
                    false,
                    "uia-select".to_string(),
                    Some(format!(
                        "uia-select pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                )
            }
        }
    }
    if let Ok(unk) = el_get_pattern(&el, UIA_TogglePatternId) {
        match unsafe { unk.query(&IID_TOGGLE_PATTERN) } {
            Ok(pat) => {
                if let Err(msg) = verify_identity(&el, expect_fp, path) {
                    return (false, "uia-toggle".to_string(), Some(msg));
                }
                if crate::cancel::cancelled() {
                    return (
                        false,
                        "uia-toggle".to_string(),
                        Some(crate::deadline::cancelled_text("uia-toggle")),
                    );
                }
                let hr = fire_pattern(&pat);
                if hr == 0 {
                    pattern_settle();
                    return (true, "uia-toggle".to_string(), None);
                }
                return (
                    false,
                    "uia-toggle".to_string(),
                    Some(format!(
                        "uia-toggle pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                );
            }
            Err(hr) => {
                return (
                    false,
                    "uia-toggle".to_string(),
                    Some(format!(
                        "uia-toggle pattern call failed: {}",
                        crate::hr_text(hr)
                    )),
                )
            }
        }
    }
    (
        false,
        String::new(),
        Some(
            "element supports neither Invoke, SelectionItem nor Toggle: there is no pixel \
             fallback, because fallback:\"click\" is refused with no_cursor_policy and the \
             pointer is never moved"
                .to_string(),
        ),
    )
}

/// Expand or collapse the UIA element at `path` via ExpandCollapse.
/// Only that pattern is tried: a SplitButton supports both Invoke and
/// ExpandCollapse, and a state request must never blindly fire Invoke
/// (which could open a menu instead of collapsing it). `expect_fp` is
/// verified on the resolved element immediately before the call, exactly as
/// `uia_activate` does. `unconfirmed: activation needs owner permission` —
/// implemented but never exercised by the headless parity harness.
pub fn uia_expand_collapse(
    hwnd: i64,
    path: &str,
    expect_fp: &str,
    expand: bool,
) -> (bool, String, Option<String>) {
    let p = path.to_string();
    let f = expect_fp.to_string();
    match crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_expand_collapse",
        move || uia_expand_collapse_inner(hwnd, &p, &f, expand),
    ) {
        Ok(r) => r,
        Err(e) => (false, String::new(), Some(e)),
    }
}

fn uia_expand_collapse_inner(
    hwnd: i64,
    path: &str,
    expect_fp: &str,
    expand: bool,
) -> (bool, String, Option<String>) {
    let via = if expand { "uia-expand" } else { "uia-collapse" };
    let auto = match automation() {
        Ok(a) => a,
        Err(e) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {e}")),
            )
        }
    };
    let el = match element_from_handle(&auto, hwnd as HWND) {
        Ok(e) => e,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let walker = match raw_view_walker(&auto) {
        Ok(w) => w,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let el = match resolve_path_el(&walker, el, path) {
        Ok(e) => e,
        Err(msg) => return (false, String::new(), Some(msg)),
    };
    between_resolve_and_verify();
    if let Err(msg) = verify_identity(&el, expect_fp, path) {
        return (false, String::new(), Some(msg));
    }
    let unk = match el_get_pattern(&el, UIA_ExpandCollapsePatternId) {
        Ok(u) => u,
        Err(_) => {
            return (
                false,
                via.to_string(),
                Some(
                    "element has no ExpandCollapsePattern (control cannot expand/collapse)"
                        .to_string(),
                ),
            )
        }
    };
    let pat = match unsafe { unk.query(&IID_EXPANDCOLLAPSE_PATTERN) } {
        Ok(p) => p,
        Err(hr) => {
            return (
                false,
                via.to_string(),
                Some(format!(
                    "uia-expand pattern call failed: {}",
                    crate::hr_text(hr)
                )),
            )
        }
    };
    if let Err(msg) = verify_identity(&el, expect_fp, path) {
        return (false, via.to_string(), Some(msg));
    }
    let hr = expand_fire(&pat, expand);
    if hr == 0 {
        pattern_settle();
        (true, via.to_string(), None)
    } else {
        (
            false,
            via.to_string(),
            Some(format!("{via} pattern call failed: {}", crate::hr_text(hr))),
        )
    }
}

/// Read CurrentExpandCollapseState for the UIA element at `path`.
/// Read-only (no focus/input); Err on any COM failure.
pub fn uia_expand_state(hwnd: i64, path: &str) -> Result<i32, String> {
    let p = path.to_string();
    crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_expand_state",
        move || uia_expand_state_inner(hwnd, &p),
    )?
}

fn uia_expand_state_inner(hwnd: i64, path: &str) -> Result<i32, String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd as HWND)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    let unk = el_get_pattern(&el, UIA_ExpandCollapsePatternId)
        .map_err(|_| "element has no ExpandCollapsePattern".to_string())?;
    let pat = unsafe { unk.query(&IID_EXPANDCOLLAPSE_PATTERN) }
        .map_err(|hr| format!("uia-expand pattern call failed: {}", crate::hr_text(hr)))?;
    expand_state_raw(&pat)
        .map_err(|hr| format!("uia-expand state read failed: {}", crate::hr_text(hr)))
}

/// Read RangeValue.CurrentValue for the UIA element at `path`.
/// Read-only (no focus/input); Err on any COM failure or missing pattern.
pub fn uia_range_value(hwnd: i64, path: &str) -> Result<f64, String> {
    let p = path.to_string();
    crate::deadline::bound(crate::deadline::Family::Uia, "uia_range_value", move || {
        uia_range_value_inner(hwnd, &p)
    })?
}

fn uia_range_value_inner(hwnd: i64, path: &str) -> Result<f64, String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd as HWND)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    let unk = el_get_pattern(&el, UIA_RangeValuePatternId)
        .map_err(|_| "element has no RangeValuePattern".to_string())?;
    let pat = unsafe { unk.query(&IID_RANGEVALUE_PATTERN) }
        .map_err(|hr| format!("uia-set-value pattern call failed: {}", crate::hr_text(hr)))?;
    range_f64(&pat, IDX_RANGE_VALUE)
        .map_err(|hr| format!("uia-set-value value read failed: {}", crate::hr_text(hr)))
}

/// Read the full TextPattern document text for the UIA element at `path`.
/// Read-only (no focus/input); Err when the pattern is missing or the
/// read fails. Callers cap the length (see `shot::cap_text`).
pub fn uia_element_text(hwnd: i64, path: &str) -> Result<String, String> {
    let p = path.to_string();
    crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_element_text",
        move || uia_element_text_inner(hwnd, &p),
    )?
}

fn uia_element_text_inner(hwnd: i64, path: &str) -> Result<String, String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd as HWND)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    let unk = el_get_pattern(&el, UIA_TextPatternId)
        .map_err(|_| "element has no TextPattern (control exposes no readable text)".to_string())?;
    let pat = unsafe { unk.query(&IID_TEXT_PATTERN) }
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))?;
    let range = text_document_range(&pat)
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))?;
    text_range_get_text(&range)
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))
}
pub fn uia_element_text_checked(hwnd: HWND, path: &str, expect_fp: &str) -> Result<String, String> {
    let h = hwnd as i64;
    let p = path.to_string();
    let f = expect_fp.to_string();
    crate::deadline::bound(
        crate::deadline::Family::Uia,
        "uia_element_text_checked",
        move || uia_element_text_checked_inner(h, &p, &f),
    )?
}

fn uia_element_text_checked_inner(
    hwnd: i64,
    path: &str,
    expect_fp: &str,
) -> Result<String, String> {
    let auto = automation().map_err(|e| format!("UIA resolve failed: {e}"))?;
    let el = element_from_handle(&auto, hwnd as HWND)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let walker = raw_view_walker(&auto)
        .map_err(|hr| format!("UIA resolve failed: {}", crate::hr_text(hr)))?;
    let el = resolve_path_el(&walker, el, path)?;
    verify_identity(&el, expect_fp, path)?;
    let unk = el_get_pattern(&el, UIA_TextPatternId)
        .map_err(|_| "element has no TextPattern (control exposes no readable text)".to_string())?;
    let pat = unsafe { unk.query(&IID_TEXT_PATTERN) }
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))?;
    let range = text_document_range(&pat)
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))?;
    let text = text_range_get_text(&range)
        .map_err(|hr| format!("uia text read failed: {}", crate::hr_text(hr)))?;
    verify_identity(&el, expect_fp, path)?;
    Ok(text)
}

fn uia_set_value_range(el: &Iface, text: &str) -> (bool, String, Option<String>) {
    let via = "uia-set-value".to_string();
    let unk = match el_get_pattern(el, UIA_RangeValuePatternId) {
        Ok(u) => u,
        Err(_) => {
            return (
                false,
                via,
                Some(
                    "element has no ValuePattern (control is not editable via ValuePattern)"
                        .to_string(),
                ),
            )
        }
    };
    let pat = match unsafe { unk.query(&IID_RANGEVALUE_PATTERN) } {
        Ok(p) => p,
        Err(hr) => {
            return (
                false,
                via,
                Some(format!(
                    "uia-set-value pattern call failed: {}",
                    crate::hr_text(hr)
                )),
            )
        }
    };
    if range_is_readonly(&pat) == Some(true) {
        return (
            false,
            via,
            Some("element is read-only (RangeValue.IsReadOnly)".to_string()),
        );
    }
    let (min, max) = match (
        range_f64(&pat, IDX_RANGE_MINIMUM),
        range_f64(&pat, IDX_RANGE_MAXIMUM),
    ) {
        (Ok(lo), Ok(hi)) => (lo, hi),
        _ => {
            return (
                false,
                via,
                Some("uia-set-value range read failed (cannot read RangeValue bounds)".to_string()),
            )
        }
    };
    let v = match parse_range_value(text, min, max) {
        Ok(v) => v,
        Err(e) => return (false, via, Some(e)),
    };
    let hr = range_set(&pat, v);
    if hr == 0 {
        (true, via, None)
    } else {
        (
            false,
            via,
            Some(format!(
                "uia-set-value pattern call failed: {}",
                crate::hr_text(hr)
            )),
        )
    }
}
/// Write `text` into the UIA element at `path` via ValuePattern.SetValue,
/// falling back to RangeValue.SetValue for numeric controls (sliders)
/// when ValuePattern is absent.
/// resolve failures (`UIA resolve failed:` / `went stale`), no ValuePattern,
/// read-only, and pattern-call failure. Via is `uia-set-value` for every
/// pattern-level outcome, empty for resolve failures (the caller maps empty
/// to `none`, mirroring `uia_activate`).
pub fn uia_set_value(hwnd: i64, path: &str, text: &str) -> (bool, String, Option<String>) {
    let (p, t) = (path.to_string(), text.to_string());
    match crate::deadline::bound(crate::deadline::Family::Uia, "uia_set_value", move || {
        uia_set_value_inner(hwnd, &p, &t)
    }) {
        Ok(r) => r,
        Err(e) => (false, String::new(), Some(e)),
    }
}

fn uia_set_value_inner(hwnd: i64, path: &str, text: &str) -> (bool, String, Option<String>) {
    let auto = match automation() {
        Ok(a) => a,
        Err(e) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {e}")),
            )
        }
    };
    let el = match element_from_handle(&auto, hwnd as HWND) {
        Ok(e) => e,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let walker = match raw_view_walker(&auto) {
        Ok(w) => w,
        Err(hr) => {
            return (
                false,
                String::new(),
                Some(format!("UIA resolve failed: {}", crate::hr_text(hr))),
            )
        }
    };
    let el = match resolve_path_el(&walker, el, path) {
        Ok(e) => e,
        Err(msg) => return (false, String::new(), Some(msg)),
    };
    let unk = match el_get_pattern(&el, UIA_ValuePatternId) {
        Ok(u) => u,
        Err(_) => return uia_set_value_range(&el, text),
    };
    let pat = match unsafe { unk.query(&IID_VALUE_PATTERN) } {
        Ok(p) => p,
        Err(hr) => {
            return (
                false,
                "uia-set-value".to_string(),
                Some(format!(
                    "uia-set-value pattern call failed: {}",
                    crate::hr_text(hr)
                )),
            )
        }
    };
    if value_is_readonly(&pat) == Some(true) {
        return (
            false,
            "uia-set-value".to_string(),
            Some("element is read-only (ValuePattern.IsReadOnly)".to_string()),
        );
    }
    let hr = value_set(&pat, text);
    if hr == 0 {
        (true, "uia-set-value".to_string(), None)
    } else {
        (
            false,
            "uia-set-value".to_string(),
            Some(format!(
                "uia-set-value pattern call failed: {}",
                crate::hr_text(hr)
            )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pager: &mut Pager, pattern: &[bool]) -> Vec<PageAction> {
        pattern.iter().map(|&a| pager.observe(a)).collect()
    }

    #[test]
    fn pager_collects_first_page_and_reports_no_more() {
        let mut p = Pager::new(0, 200);
        let acts = run(&mut p, &[true; 200]);
        assert!(acts.iter().all(|a| *a == PageAction::Collect));
        assert!(
            p.truncated,
            "a full page sets truncated (legacy cap semantics)"
        );
        assert!(!p.finished);
    }

    #[test]
    fn pager_201st_accepted_stops() {
        let mut p = Pager::new(0, 200);
        run(&mut p, &[true; 200]);
        assert_eq!(p.observe(true), PageAction::Stop);
        assert!(p.truncated);
        assert!(p.finished);
        assert_eq!(p.observe(true), PageAction::Skip);
    }

    #[test]
    fn pager_skips_offset_then_collects() {
        let mut p = Pager::new(5, 200);
        let acts = run(&mut p, &[true; 10]);
        assert_eq!(&acts[..5], &[PageAction::Skip; 5]);
        assert_eq!(&acts[5..], &[PageAction::Collect; 5]);
        assert!(!p.truncated);
        assert_eq!(p.seen, 10);
        assert_eq!(p.collected, 5);
    }

    #[test]
    fn pager_offset_page_stops_when_more_remain() {
        let mut p = Pager::new(5, 200);
        run(&mut p, &[true; 205]);
        assert_eq!(p.observe(true), PageAction::Stop);
    }

    #[test]
    fn pager_offset_past_end_collects_nothing() {
        let mut p = Pager::new(1000, 200);
        let acts = run(&mut p, &[true; 3]);
        assert!(acts.iter().all(|a| *a == PageAction::Skip));
        assert!(!p.truncated);
    }

    #[test]
    fn pager_ignores_unaccepted_without_counting() {
        let mut p = Pager::new(0, 200);
        let acts = run(&mut p, &[false, false, true, false, true]);
        assert_eq!(
            acts,
            vec![
                PageAction::Skip,
                PageAction::Skip,
                PageAction::Collect,
                PageAction::Skip,
                PageAction::Collect,
            ]
        );
        assert_eq!(p.seen, 2, "unaccepted visits must not advance the page");
        assert_eq!(p.collected, 2);
    }

    #[test]
    fn pager_offset_page_exactly_full() {
        let mut p = Pager::new(5, 200);
        let acts = run(&mut p, &[true; 205]);
        assert_eq!(&acts[..5], &[PageAction::Skip; 5]);
        assert_eq!(&acts[5..], &[PageAction::Collect; 200]);
        assert!(p.truncated);
        assert!(!p.finished);
    }

    #[test]
    fn pager_empty_stream_stays_clean() {
        let p = Pager::new(0, 200);
        assert!(!p.truncated);
        assert!(!p.finished);
    }

    #[test]
    fn parse_range_value_table() {
        assert_eq!(parse_range_value("42", 0.0, 100.0), Ok(42.0));
        assert_eq!(parse_range_value(" 3.5 ", 0.0, 100.0), Ok(3.5));
        assert_eq!(parse_range_value("0", 0.0, 100.0), Ok(0.0));
        assert_eq!(parse_range_value("100", 0.0, 100.0), Ok(100.0));
        assert!(
            parse_range_value("abc", 0.0, 100.0).is_err(),
            "non-numeric must fail"
        );
        assert!(
            parse_range_value("", 0.0, 100.0).is_err(),
            "empty must fail"
        );
        assert!(
            parse_range_value("NaN", 0.0, 100.0).is_err(),
            "NaN must fail"
        );
        assert!(
            parse_range_value("inf", 0.0, 100.0).is_err(),
            "inf must fail"
        );
        let e = parse_range_value("200", 0.0, 100.0).unwrap_err();
        assert!(
            e.contains("out of range") && e.contains("0..100"),
            "range error must name the bound, got: {e}"
        );
        assert!(parse_range_value("-1", 0.0, 100.0).is_err());
    }

    #[test]
    fn checked_text_refuses_a_wrong_fingerprint() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let model = crate::shot::element_model(f.hwnd(), crate::UIA_DEPTH_LIMIT, 0);
        if model.backend != "uia" {
            println!("SKIP checked_text_refuses_a_wrong_fingerprint: UIA unavailable");
            return;
        }
        let e = model.entries.first().expect("fixture entry");
        let path = e.get("path").and_then(|v| v.as_str()).expect("path");
        let fp = e.get("fp").and_then(|v| v.as_str()).expect("fp");
        let wrong = if fp == "0".repeat(16) {
            "1".repeat(16)
        } else {
            "0".repeat(16)
        };
        let err =
            uia_element_text_checked(f.hwnd(), path, &wrong).expect_err("wrong fp must refuse");
        assert!(err.starts_with(crate::shot::STALE_REF), "{err}");
    }

    #[test]
    fn expand_state_names_match_windows_numbering() {
        assert_eq!(expand_state_name(0), "Collapsed");
        assert_eq!(expand_state_name(1), "Expanded");
        assert_eq!(expand_state_name(2), "PartiallyExpanded");
        assert_eq!(expand_state_name(3), "LeafNode");
        assert_eq!(expand_state_name(99), "Unknown");
    }
}
