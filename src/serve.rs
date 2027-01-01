use crate::burst::do_burst;
use crate::schemas::{TOOL_DO, TOOL_ELEMENTS, TOOL_LIST_WINDOWS, TOOL_OCR, TOOL_SCREENSHOT};
use crate::screen::{dispatch_screenshot, ShotArgs};
use crate::shot::{compact_entry, element_model_filtered, elements_object};
use crate::{
    check_no_extra, coerce_int, err_result_text, missing_arg, opt_bool, opt_int, opt_str, py_dumps,
    req_bool, req_int, req_str, verr_text, wrapped_text, ALL_VERSIONS, LATEST_VERSION,
    MODERN_VERSION, SUPPORTED_VERSIONS,
};
use serde_json::{Map, Value};
use std::io::{BufRead, Write};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, RecvTimeoutError},
    Arc, Condvar, LazyLock, Mutex,
};
use std::time::{Duration, Instant};

const WORKER_COUNT: usize = 4;
const MAX_IN_FLIGHT: usize = 8;
const CLIENT_POLL_INTERVAL: Duration = Duration::from_millis(20);
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const INPUT_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(310);

struct InputGuard;

static INPUT_BUSY: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));
static INPUT_FREE: LazyLock<Condvar> = LazyLock::new(Condvar::new);

impl Drop for InputGuard {
    fn drop(&mut self) {
        *INPUT_BUSY.lock().unwrap_or_else(|e| e.into_inner()) = false;
        INPUT_FREE.notify_one();
    }
}

fn lock_input_cancellable() -> Option<InputGuard> {
    let started = Instant::now();
    loop {
        let mut busy = INPUT_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if !*busy {
            *busy = true;
            return Some(InputGuard);
        }
        if crate::cancel::cancelled() || started.elapsed() >= INPUT_LOCK_WAIT_TIMEOUT {
            return None;
        }
        let (guard, _timeout) = match INPUT_FREE.wait_timeout(busy, Duration::from_millis(50)) {
            Ok(pair) => pair,
            Err(poisoned) => poisoned.into_inner(),
        };
        busy = guard;
        drop(busy);
    }
}

fn emit_line<W: Write>(sink: &Mutex<W>, line: String) -> std::io::Result<()> {
    let mut g = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    writeln!(g, "{line}")?;
    g.flush()
}

fn result_line(id: &Value, result: &str) -> String {
    let ids = serde_json::to_string(id).unwrap();
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{ids},\"result\":{result}}}")
}

fn error_line(id: &Value, code: i64, msg: &str) -> String {
    let ids = serde_json::to_string(id).unwrap();
    let ms = serde_json::to_string(msg).unwrap();
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{ids},\"error\":{{\"code\":{code},\"message\":{ms}}}}}")
}

fn error_data_line(id: &Value, code: i64, msg: &str, data: &Value) -> String {
    let ids = serde_json::to_string(id).unwrap();
    let ms = serde_json::to_string(msg).unwrap();
    let ds = serde_json::to_string(data).unwrap();
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{ids},\"error\":{{\"code\":{code},\"message\":{ms},\"data\":{ds}}}}}")
}

fn write_result<W: Write>(out: &Mutex<W>, id: &Value, result: &str) -> std::io::Result<()> {
    emit_line(out, result_line(id, result))
}

fn write_error<W: Write>(out: &Mutex<W>, id: &Value, code: i64, msg: &str) -> std::io::Result<()> {
    emit_line(out, error_line(id, code, msg))
}

fn write_error_with_data<W: Write>(
    out: &Mutex<W>,
    id: &Value,
    code: i64,
    msg: &str,
    data: &Value,
) -> std::io::Result<()> {
    emit_line(out, error_data_line(id, code, msg, data))
}

fn init_result(params: &Value) -> String {
    let v = params
        .get("protocolVersion")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let echo = if SUPPORTED_VERSIONS.contains(&v) {
        v
    } else if v == MODERN_VERSION {
        MODERN_VERSION
    } else {
        LATEST_VERSION
    };
    format!(
        "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{{\"listChanged\":false}}}},\"serverInfo\":{{\"name\":\"puppet\",\"title\":\"Puppet Flash\",\"version\":{}}},\"instructions\":{}}}",
        serde_json::to_string(echo).unwrap(),
        serde_json::to_string(env!("CARGO_PKG_VERSION")).unwrap(),
        serde_json::to_string(&crate::claims::instructions()).unwrap()
    )
}

fn tools_list_result() -> String {
    format!("{{\"tools\":[{TOOL_LIST_WINDOWS},{TOOL_ELEMENTS},{TOOL_SCREENSHOT},{TOOL_DO},{TOOL_OCR}]}}")
}

fn discover_result() -> String {
    let supported: Vec<Value> = ALL_VERSIONS.iter().map(|v| Value::from(*v)).collect();
    format!(
        "{{\"supportedVersions\":{},\"capabilities\":{{\"tools\":{{\"listChanged\":false}}}},\"serverInfo\":{{\"name\":\"puppet\",\"title\":\"Puppet Flash\",\"version\":{}}},\"instructions\":{}}}",
        serde_json::to_string(&Value::Array(supported)).unwrap(),
        serde_json::to_string(env!("CARGO_PKG_VERSION")).unwrap(),
        serde_json::to_string(&crate::claims::instructions()).unwrap()
    )
}

fn meta_version(v: &Value) -> Option<Value> {
    v.get("params")?
        .as_object()?
        .get("_meta")?
        .as_object()?
        .get("io.modelcontextprotocol/protocolVersion")
        .cloned()
}

fn with_result_type(result: &str) -> String {
    let t = result.trim_end();
    match t.strip_suffix('}') {
        Some(body) => format!("{body},\"resultType\":\"complete\"}}"),
        None => result.to_string(),
    }
}

fn with_completion_envelope(result: &str) -> String {
    let t = result.trim_end();
    match t.strip_suffix('}') {
        Some(body) => {
            format!("{body},\"resultType\":\"complete\",\"ttlMs\":0,\"cacheScope\":\"private\"}}")
        }
        None => result.to_string(),
    }
}

fn call_elements(args: &Map<String, Value>) -> String {
    let mut errs = Vec::new();
    let fg_before =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() as i64 };
    let mut cur_before = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    let cur_ok =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cur_before) != 0 };
    check_no_extra(
        args,
        &mut errs,
        &[
            "title",
            "hwnd",
            "detail",
            "max_depth",
            "offset",
            "target",
            "role",
            "name",
            "visible",
            "region",
        ],
    );
    let title = opt_str(args, &mut errs, "title");
    let hwnd = opt_int(args, &mut errs, "hwnd");
    let target = opt_target(args, &mut errs);
    let detail = req_bool(args, &mut errs, "detail");
    let max_depth = req_int(args, &mut errs, "max_depth", 8);
    let offset = req_int(args, &mut errs, "offset", 0);
    let role = opt_str(args, &mut errs, "role");
    let name = opt_str(args, &mut errs, "name");
    let visible = opt_bool(args, &mut errs, "visible");
    let region = opt_region(args, &mut errs);
    if !errs.is_empty() {
        return err_result_text(&verr_text("elements", &errs));
    }
    let (t, h, tg, d, md, off) = (
        title.unwrap(),
        hwnd.unwrap(),
        target.unwrap(),
        detail.unwrap(),
        max_depth.unwrap(),
        offset.unwrap(),
    );
    let filters = crate::shot::ElementFilters {
        role: role.unwrap().filter(|s| !s.trim().is_empty()),
        name: name.unwrap().filter(|s| !s.trim().is_empty()),
        visible: visible.unwrap(),
        region: region.unwrap(),
    };
    if !(1..=32).contains(&md) {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::from(false));
        payload.insert(
            "error".to_string(),
            Value::from(format!("max_depth must be an integer 1..32 (got {md})")),
        );
        return wrapped_text(&py_dumps(&Value::Object(payload)));
    }
    if off < 0 {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::from(false));
        payload.insert(
            "error".to_string(),
            Value::from(format!("offset must be an integer >= 0 (got {off})")),
        );
        return wrapped_text(&py_dumps(&Value::Object(payload)));
    }
    let mut locked: Option<crate::target::TargetLock> = None;
    let (hwnd_r, err, cands) = match tg {
        Some(v) => match crate::target::TargetSpec::parse(&v) {
            Err(e) => (None, Some(e.text()), e.candidates.clone()),
            Ok(spec) => match crate::target::lock(&spec) {
                Err(e) => (None, Some(e.text()), e.candidates.clone()),
                Ok(l) => {
                    let h = l.hwnd as windows_sys::Win32::Foundation::HWND;
                    locked = Some(l);
                    (Some(h), None, None)
                }
            },
        },
        None => match crate::cap::lock_legacy(h, t.as_deref()) {
            Ok(l) => {
                let hw = l.hwnd as windows_sys::Win32::Foundation::HWND;
                locked = Some(l);
                (Some(hw), None, None)
            }
            Err(e) => (None, Some(e.text()), e.candidates.clone()),
        },
    };
    if hwnd_r.is_none() {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::from(false));
        payload.insert("error".to_string(), Value::from(err.unwrap()));
        if let Some(c) = cands {
            payload.insert(
                "candidates".to_string(),
                Value::from(c.into_iter().map(Value::Object).collect::<Vec<_>>()),
            );
        }
        return wrapped_text(&py_dumps(&Value::Object(payload)));
    }
    if let Err(e) = crate::screen::revalidate_locked(&locked) {
        let mut payload = Map::new();
        payload.insert("ok".to_string(), Value::from(false));
        payload.insert("code".to_string(), Value::from("target_gone"));
        payload.insert("error".to_string(), Value::from(e));
        return wrapped_text(&py_dumps(&Value::Object(payload)));
    }
    let model = element_model_filtered(hwnd_r.unwrap(), md, off as usize, &filters);
    let entries: Vec<Value> = if d {
        model
            .entries
            .into_iter()
            .map(|mut e| {
                if model.backend == "uia" {
                    if let Some(path) = e.get("path").and_then(|v| v.as_str()) {
                        let fp = e.get("fp").and_then(|v| v.as_str()).unwrap_or("");
                        match crate::uia::uia_element_text_checked(hwnd_r.unwrap(), path, fp) {
                            Ok(full) => {
                                let (text, truncated) = crate::shot::cap_text(&full);
                                e.insert("text".to_string(), Value::from(text));
                                e.insert("text_truncated".to_string(), Value::from(truncated));
                            }
                            Err(err) => {
                                let code = err.split(':').next().unwrap_or("").trim().to_string();
                                e.insert("text_error".to_string(), Value::from(code));
                            }
                        }
                    }
                }
                Value::Object(e)
            })
            .collect()
    } else {
        model
            .entries
            .iter()
            .map(compact_entry)
            .map(Value::Object)
            .collect()
    };
    let o = elements_object(
        &model.backend,
        model.truncated,
        entries,
        &model.detail,
        model.next_offset,
    );
    let mut o = o;
    let mut cur_after = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    let cur_ok2 =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cur_after) != 0 };
    o.insert(
        "foregroundUnchanged".to_string(),
        Value::from(
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() as i64 }
                == fg_before,
        ),
    );
    o.insert(
        "cursorUnchanged".to_string(),
        Value::from(
            !cur_ok || !cur_ok2 || (cur_after.x == cur_before.x && cur_after.y == cur_before.y),
        ),
    );
    wrapped_text(&py_dumps(&Value::Object(o)))
}

fn call_screenshot(args: &Map<String, Value>) -> String {
    let mut errs = Vec::new();
    check_no_extra(
        args,
        &mut errs,
        &[
            "region",
            "window",
            "max_px",
            "fmt",
            "quality",
            "grid",
            "allow_crop_fallback",
            "target",
            "out",
            "overwrite",
            "element",
            "expect_fp",
        ],
    );
    let display: i64 = -1;
    let region: Option<Option<Vec<Value>>> = match args.get("region") {
        None | Some(Value::Null) => Some(None),
        Some(Value::Array(a)) => Some(Some(a.clone())),
        Some(v) => {
            errs.push(crate::VErr {
                loc: "region".to_string(),
                msg: "Input should be a valid array".to_string(),
                typ: "list_type".to_string(),
                iv: crate::render_iv(v),
                it: crate::input_type_of(v).to_string(),
            });
            None
        }
    };
    let window = opt_str(args, &mut errs, "window");
    let target = opt_target(args, &mut errs);
    let max_px: Option<Option<i64>> = match args.get("max_px") {
        None => Some(Some(800)),
        Some(Value::Null) => Some(Some(1280)),
        Some(v) => match coerce_int(v) {
            Ok(i) => Some(Some(i.clamp(1, 1280))),
            Err((msg, typ)) => {
                errs.push(crate::VErr {
                    loc: "max_px".to_string(),
                    msg,
                    typ,
                    iv: crate::render_iv(v),
                    it: crate::input_type_of(v).to_string(),
                });
                None
            }
        },
    };
    let out = opt_str(args, &mut errs, "out");
    let overwrite = req_bool(args, &mut errs, "overwrite");
    let element = opt_str(args, &mut errs, "element");
    let expect_fp = opt_str(args, &mut errs, "expect_fp");
    let fmt = req_str(args, &mut errs, "fmt", "jpeg");
    let quality_supplied = !matches!(args.get("quality"), None | Some(Value::Null));
    let quality = req_int(args, &mut errs, "quality", 80);
    let grid = req_bool(args, &mut errs, "grid");
    let allow_crop_fallback = req_bool(args, &mut errs, "allow_crop_fallback");
    if !errs.is_empty() {
        return err_result_text(&verr_text("screenshot", &errs));
    }
    dispatch_screenshot(&ShotArgs {
        display,
        region: region.unwrap(),
        window: window.unwrap(),
        max_px: max_px.unwrap(),
        fmt: fmt.unwrap(),
        quality: if quality_supplied {
            Some(quality.unwrap())
        } else {
            None
        },
        grid: grid.unwrap(),
        allow_crop_fallback: allow_crop_fallback.unwrap(),
        out: out.unwrap(),
        overwrite: overwrite.unwrap(),
        target: target.unwrap(),
        element: element.unwrap(),
        expect_fp: expect_fp.unwrap(),
    })
}

fn call_do(args: &Map<String, Value>) -> String {
    let mut errs = Vec::new();
    check_no_extra(
        args,
        &mut errs,
        &[
            "actions",
            "target",
            "dry_run",
            "settle_ms",
            "compact",
            "focus_guard",
        ],
    );
    let actions: Option<Vec<Value>> = match args.get("actions") {
        None => {
            errs.push(missing_arg("do", args, "actions"));
            None
        }
        Some(Value::Array(a)) => Some(a.clone()),
        Some(v) => {
            errs.push(crate::VErr {
                loc: "actions".to_string(),
                msg: "Input should be a valid list".to_string(),
                typ: "list_type".to_string(),
                iv: crate::render_iv(v),
                it: crate::input_type_of(v).to_string(),
            });
            None
        }
    };
    let background: Option<String> = None;
    let focus_guard = false;
    let _unused_focus_guard = focus_guard;
    let focus_guard = do_bool(args, &mut errs, "focus_guard");
    let settle_ms = req_int(args, &mut errs, "settle_ms", 0);
    let dry_run = do_bool(args, &mut errs, "dry_run");
    let compact = do_bool(args, &mut errs, "compact");
    let background_args: Option<Vec<String>> = None;
    let desktop: Option<String> = None;
    let target = opt_target(args, &mut errs);
    let allow_foreground = false;
    let allow_cursor = false;
    let allow_clipboard = false;
    if !errs.is_empty() {
        return err_result_text(&verr_text("do", &errs));
    }
    do_burst(&crate::burst::DoArgs {
        actions: &actions.unwrap(),
        background,
        background_args,
        focus_guard: focus_guard.unwrap(),
        settle_ms: settle_ms.unwrap(),
        dry_run: dry_run.unwrap(),
        desktop,
        target: target.unwrap(),
        allow_foreground,
        allow_cursor,
        allow_clipboard,
        compact: compact.unwrap(),
    })
}

fn call_ocr(args: &Map<String, Value>) -> String {
    let mut errs = Vec::new();
    check_no_extra(
        args,
        &mut errs,
        &[
            "action",
            "target",
            "window",
            "region",
            "language",
            "id",
            "interval_ms",
            "ring_size",
            "timeout_ms",
            "since_seq",
        ],
    );
    let action = req_str(args, &mut errs, "action", "read");
    let target = opt_target(args, &mut errs);
    let window = opt_str(args, &mut errs, "window");
    let region = opt_region(args, &mut errs);
    let language = opt_str(args, &mut errs, "language");
    let id = opt_str(args, &mut errs, "id");
    let interval_ms = req_int(args, &mut errs, "interval_ms", 1000);
    let ring_size = req_int(args, &mut errs, "ring_size", 8);
    let timeout_ms = req_int(args, &mut errs, "timeout_ms", 5000);
    let since_seq = opt_int(args, &mut errs, "since_seq");
    if !errs.is_empty() {
        return err_result_text(&verr_text("ocr", &errs));
    }
    crate::ocr::dispatch_ocr(&crate::ocr::OcrArgs {
        action: action.unwrap(),
        target: target.unwrap(),
        window: window.unwrap(),
        region: region.unwrap(),
        language: language.unwrap(),
        id: id.unwrap(),
        interval_ms: interval_ms.unwrap(),
        ring_size: ring_size.unwrap(),
        timeout_ms: timeout_ms.unwrap(),
        since_seq: since_seq.unwrap(),
    })
}

fn opt_region(args: &Map<String, Value>, errs: &mut Vec<crate::VErr>) -> Option<Option<[i64; 4]>> {
    match args.get("region") {
        None | Some(Value::Null) => Some(None),
        Some(Value::Array(a)) => match crate::screen::parse_region(&Some(a.clone())) {
            Ok(r) => Some(r),
            Err(msg) => {
                errs.push(crate::VErr {
                    loc: "region".to_string(),
                    msg: msg.trim_start_matches("error: ").to_string(),
                    typ: "value_error".to_string(),
                    iv: crate::render_iv(&Value::Array(a.clone())),
                    it: "list".to_string(),
                });
                None
            }
        },
        Some(v) => {
            errs.push(crate::VErr {
                loc: "region".to_string(),
                msg: "Input should be a valid array".to_string(),
                typ: "list_type".to_string(),
                iv: crate::render_iv(v),
                it: crate::input_type_of(v).to_string(),
            });
            None
        }
    }
}

fn opt_target(args: &Map<String, Value>, errs: &mut Vec<crate::VErr>) -> Option<Option<Value>> {
    match args.get("target") {
        None | Some(Value::Null) => Some(None),
        Some(v @ Value::Object(_)) | Some(v @ Value::String(_)) => Some(Some(v.clone())),
        Some(v) => {
            errs.push(crate::VErr {
                loc: "target".to_string(),
                msg: "Input should be a valid dictionary or string".to_string(),
                typ: "model_type".to_string(),
                iv: crate::render_iv(v),
                it: crate::input_type_of(v).to_string(),
            });
            None
        }
    }
}

fn do_bool(args: &Map<String, Value>, errs: &mut Vec<crate::VErr>, name: &str) -> Option<bool> {
    let parsing = |v: &Value| crate::VErr {
        loc: name.to_string(),
        msg: "Input should be a valid boolean, unable to interpret input".to_string(),
        typ: "bool_parsing".to_string(),
        iv: crate::render_iv(v),
        it: crate::input_type_of(v).to_string(),
    };
    let btype = |v: &Value| crate::VErr {
        loc: name.to_string(),
        msg: "Input should be a valid boolean".to_string(),
        typ: "bool_type".to_string(),
        iv: crate::render_iv(v),
        it: crate::input_type_of(v).to_string(),
    };
    match args.get(name) {
        None => Some(false),
        Some(Value::Null) => {
            errs.push(btype(&Value::Null));
            None
        }
        Some(Value::Bool(b)) => Some(*b),
        Some(v @ Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    Some(false)
                } else if i == 1 {
                    Some(true)
                } else {
                    errs.push(parsing(v));
                    None
                }
            } else if let Some(u) = n.as_u64() {
                if u <= 1 {
                    Some(u == 1)
                } else {
                    errs.push(parsing(v));
                    None
                }
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    Some(false)
                } else if f == 1.0 {
                    Some(true)
                } else if f.is_finite() && f.fract() == 0.0 {
                    errs.push(parsing(v));
                    None
                } else {
                    errs.push(btype(v));
                    None
                }
            } else {
                errs.push(btype(v));
                None
            }
        }
        Some(v @ Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" | "t" => Some(true),
            "false" | "0" | "no" | "n" | "off" | "f" => Some(false),
            _ => {
                errs.push(parsing(v));
                None
            }
        },
        Some(v) => {
            errs.push(btype(v));
            None
        }
    }
}

fn call_list_windows(args: &Map<String, Value>) -> String {
    let mut errs = Vec::new();
    check_no_extra(args, &mut errs, &[]);
    if !errs.is_empty() {
        return err_result_text(&verr_text("list_windows", &errs));
    }
    let mut out: Vec<Map<String, Value>> = Vec::new();
    let mut cache: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    for h in crate::enum_windows() {
        if let Some(info) = crate::window_info_trimmed(h, &mut cache) {
            out.push(info);
        }
    }
    wrapped_text(&crate::py_dumps(&Value::Array(
        out.into_iter().map(Value::Object).collect(),
    )))
}

fn tools_call(params: &Value) -> String {
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args: Map<String, Value> = match params.get("arguments") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    match name {
        "screenshot" => call_screenshot(&args),
        "list_windows" => call_list_windows(&args),
        "do" => call_do(&args),
        "elements" => call_elements(&args),
        "ocr" => call_ocr(&args),
        _ => err_result_text(&format!("Unknown tool: '{name}'")),
    }
}

struct ToolJob {
    id: Value,
    id_key: String,
    params: Value,
    modern: bool,
}

struct AdmissionGuard {
    in_flight: Arc<AtomicUsize>,
}

impl AdmissionGuard {
    fn new(in_flight: &Arc<AtomicUsize>) -> Self {
        Self {
            in_flight: in_flight.clone(),
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        crate::cancel::clear_current();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Action {
    Result(String),
    InvalidParams,
}

enum JobOutcome {
    Emit(String),
    Drop,
}

fn production_execute(job: &ToolJob) -> Action {
    match job.params.get("arguments") {
        None | Some(Value::Null) | Some(Value::Object(_)) => {
            let r = tools_call(&job.params);
            let name = job
                .params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let r = conform_tool_result(&r, &name);
            Action::Result(if job.modern { with_result_type(&r) } else { r })
        }
        Some(_) => Action::InvalidParams,
    }
}

fn conform_tool_result(result: &str, tool: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(result) else {
        return result.to_string();
    };
    if v.get("isError") != Some(&Value::Bool(true)) {
        return result.to_string();
    }
    let existing = v
        .get("structuredContent")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let err_text = existing
        .get("error")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            v.get("content")
                .and_then(|c| c.as_array())
                .and_then(|blocks| {
                    blocks
                        .iter()
                        .find_map(|b| b.get("text").and_then(|t| t.as_str()))
                })
                .unwrap_or("error")
                .to_string()
        });
    let mut sc: Map<String, Value> = match &existing {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    match tool {
        "list_windows" => {
            sc.entry("windows".to_string())
                .or_insert(Value::Array(Vec::new()));
        }
        "elements" => {
            sc.entry("backend".to_string())
                .or_insert(Value::from("uia"));
            sc.entry("truncated".to_string())
                .or_insert(Value::from(false));
            sc.entry("rect_space".to_string())
                .or_insert(Value::from("screen"));
            sc.entry("elements".to_string())
                .or_insert(Value::Array(Vec::new()));
            sc.entry("uia_available".to_string())
                .or_insert(Value::from(false));
            sc.entry("empty".to_string()).or_insert(Value::from(true));
            sc.entry("depth_capped".to_string())
                .or_insert(Value::from(false));
            sc.entry("depth_limit".to_string())
                .or_insert(Value::from(8));
        }
        "screenshot" => {
            sc.entry("image".to_string())
                .or_insert(serde_json::json!({"w": 0, "h": 0, "format": "png", "quality": 80}));
            sc.entry("source".to_string())
                .or_insert(serde_json::json!({"x": 0, "y": 0, "w": 0, "h": 0}));
            sc.entry("scale".to_string()).or_insert(Value::from(1.0));
            sc.entry("monitors".to_string())
                .or_insert(Value::Object(Map::new()));
            sc.entry("cursor".to_string())
                .or_insert(serde_json::json!({"x": 0, "y": 0}));
            sc.entry("capture".to_string())
                .or_insert(Value::Object(Map::new()));
            sc.entry("formula".to_string())
                .or_insert(Value::from(crate::FORMULA));
        }
        "do" => {
            sc.entry("results".to_string())
                .or_insert(Value::Array(Vec::new()));
            sc.entry("total_ms".to_string()).or_insert(Value::from(0.0));
            sc.entry("sendinput_calls".to_string())
                .or_insert(Value::from(0));
            sc.entry("sendinput_ms".to_string())
                .or_insert(Value::from(0.0));
            sc.entry("events".to_string()).or_insert(Value::from(0));
            sc.entry("focus_before".to_string())
                .or_insert(Value::from(0));
            sc.entry("focus_after".to_string())
                .or_insert(Value::from(0));
        }
        "ocr" => {
            sc.entry("action".to_string())
                .or_insert(Value::from("unknown"));
        }
        _ => {}
    }
    sc.insert("ok".to_string(), Value::from(false));
    sc.insert("error".to_string(), Value::from(err_text));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("structuredContent".to_string(), Value::Object(sc));
    }
    serde_json::to_string(&v).unwrap_or_else(|_| result.to_string())
}

fn run_tool_job<W, F>(
    job: ToolJob,
    sink: &Mutex<W>,
    in_flight: Arc<AtomicUsize>,
    client_dead: &AtomicBool,
    execute: F,
) where
    W: Write,
    F: FnOnce(&ToolJob) -> Action,
{
    let id = job.id.clone();
    let id_key = job.id_key.clone();
    let token = crate::cancel::get(&id_key);
    let _admission = AdmissionGuard::new(&in_flight);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_tool_job_inner(&job, token.clone(), execute)
    }));
    match outcome {
        Ok(JobOutcome::Emit(line)) => {
            let mut g = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let cancelled = token.as_ref().is_some_and(|t| t.load(Ordering::SeqCst));
            if !cancelled && writeln!(g, "{line}").and_then(|_| g.flush()).is_err() {
                client_dead.store(true, Ordering::SeqCst);
            }
            crate::cancel::remove(&id_key);
        }
        Ok(JobOutcome::Drop) => {
            crate::cancel::remove(&id_key);
        }
        Err(_) => {
            let mut g = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let cancelled = token.as_ref().is_some_and(|t| t.load(Ordering::SeqCst));
            if !cancelled && token.is_some() {
                let line = error_line(&id, -32603, "Internal error");
                if writeln!(g, "{line}").and_then(|_| g.flush()).is_err() {
                    client_dead.store(true, Ordering::SeqCst);
                }
            }
            if token.is_some() {
                crate::cancel::remove(&id_key);
            }
        }
    }
}

fn run_tool_job_inner<F>(job: &ToolJob, token: Option<Arc<AtomicBool>>, execute: F) -> JobOutcome
where
    F: FnOnce(&ToolJob) -> Action,
{
    let Some(token) = token else {
        return JobOutcome::Drop;
    };
    crate::cancel::set_current(token.clone());
    if token.load(Ordering::SeqCst) {
        return JobOutcome::Drop;
    }
    let name = job
        .params
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("");
    let _input = if name == "do" {
        match lock_input_cancellable() {
            Some(g) => Some(g),
            None => {
                return JobOutcome::Drop;
            }
        }
    } else {
        None
    };
    if token.load(Ordering::SeqCst) {
        return JobOutcome::Drop;
    }
    let action = execute(job);
    if token.load(Ordering::SeqCst) {
        return JobOutcome::Drop;
    }
    let line = match action {
        Action::Result(r) => result_line(&job.id, &r),
        Action::InvalidParams => error_line(
            &job.id,
            -32602,
            "Invalid params: arguments must be an object",
        ),
    };
    JobOutcome::Emit(line)
}

fn handle_fast<W: Write>(
    v: &Value,
    sink: &Mutex<W>,
    tx: &mpsc::Sender<ToolJob>,
    in_flight: &AtomicUsize,
) -> bool {
    let id = v.get("id").cloned();
    let method_ok = v.get("method").and_then(|m| m.as_str()).is_some();
    let jsonrpc_ok = v.get("jsonrpc").and_then(|j| j.as_str()) == Some("2.0");
    if !method_ok || !jsonrpc_ok {
        return match id {
            None => false,
            Some(id) => write_error(sink, &id, -32600, "Invalid Request").is_err(),
        };
    }
    let m = v.get("method").and_then(|m| m.as_str()).unwrap();
    let Some(id) = id else {
        if m == "notifications/cancelled" {
            if let Some(rid) = v.get("params").and_then(|p| p.get("requestId")) {
                let key = serde_json::to_string(rid).unwrap();
                let _g = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                crate::cancel::cancel(&key);
            }
        }
        return false;
    };
    if let Some(req) = meta_version(v) {
        let known = req.as_str().is_some_and(|s| ALL_VERSIONS.contains(&s));
        if !known {
            let data = serde_json::json!({
                "supported": ALL_VERSIONS,
                "requested": req,
            });
            return write_error_with_data(sink, &id, -32022, "Unsupported protocol version", &data)
                .is_err();
        }
    }
    let modern = meta_version(v).and_then(|r| r.as_str().map(|s| s.to_string()))
        == Some(MODERN_VERSION.to_string());
    match m {
        "initialize" => {
            let p = v.get("params").cloned().unwrap_or(Value::Null);
            write_result(sink, &id, &init_result(&p)).is_err()
        }
        "server/discover" => {
            write_result(sink, &id, &with_completion_envelope(&discover_result())).is_err()
        }
        "tools/list" => {
            let r = tools_list_result();
            if modern {
                write_result(sink, &id, &with_completion_envelope(&r)).is_err()
            } else {
                write_result(sink, &id, &r).is_err()
            }
        }
        "tools/call" => {
            let name = v
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if !crate::claims::TOOL_LINES
                .iter()
                .any(|(known, _)| *known == name)
            {
                return write_error(sink, &id, -32602, &format!("Unknown tool: {name}")).is_err();
            }
            if in_flight.load(Ordering::SeqCst) >= MAX_IN_FLIGHT {
                return write_error(sink, &id, -32603, "Server busy").is_err();
            }
            let id_key = serde_json::to_string(&id).unwrap();
            crate::cancel::register(&id_key);
            in_flight.fetch_add(1, Ordering::SeqCst);
            let job = ToolJob {
                id,
                id_key: id_key.clone(),
                params: v.get("params").cloned().unwrap_or(Value::Null),
                modern,
            };
            if tx.send(job).is_err() {
                crate::cancel::remove(&id_key);
                in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            false
        }
        "ping" => write_result(sink, &id, "{}").is_err(),
        _ if m.starts_with("notifications/") => false,
        _ => write_error(sink, &id, -32601, &format!("Method not found: {m}")).is_err(),
    }
}

pub fn run() {
    let stdin = std::io::stdin();
    let sink = Arc::new(Mutex::new(std::io::stdout()));
    let code = pump(std::io::BufReader::new(stdin), sink);
    if code != 0 {
        std::process::exit(code);
    }
}

fn pump<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    reader: R,
    sink: Arc<Mutex<W>>,
) -> i32 {
    let (tx, rx) = mpsc::channel::<ToolJob>();
    let rx = Arc::new(Mutex::new(rx));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let client_dead = Arc::new(AtomicBool::new(false));
    for _ in 0..WORKER_COUNT {
        let rx = rx.clone();
        let sink = sink.clone();
        let in_flight = in_flight.clone();
        let client_dead = client_dead.clone();
        std::thread::spawn(move || loop {
            let job = {
                let rxg = rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                rxg.recv_timeout(WORKER_POLL_INTERVAL)
            };
            match job {
                Ok(j) => run_tool_job(
                    j,
                    &sink,
                    in_flight.clone(),
                    &client_dead,
                    production_execute,
                ),
                Err(RecvTimeoutError::Timeout) => {
                    if client_dead.load(Ordering::SeqCst) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        });
    }
    let (line_tx, line_rx) = mpsc::channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let reader = reader;
        for line in reader.lines() {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });
    let sink_ref: &Mutex<W> = &sink;
    let mut exit_code: i32 = 0;
    loop {
        if client_dead.load(Ordering::SeqCst) {
            exit_code = 1;
            break;
        }
        let line = match line_rx.recv_timeout(CLIENT_POLL_INTERVAL) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(t) {
            Ok(v) => v,
            Err(_) => {
                if write_error(sink_ref, &Value::Null, -32700, "Parse error").is_err() {
                    exit_code = 1;
                    break;
                }
                continue;
            }
        };
        if v.is_array() {
            if write_error(sink_ref, &Value::Null, -32600, "Invalid Request").is_err() {
                exit_code = 1;
                break;
            }
            continue;
        }
        if !v.is_object() {
            if write_error(sink_ref, &Value::Null, -32600, "Invalid Request").is_err() {
                exit_code = 1;
                break;
            }
            continue;
        }
        if handle_fast(&v, sink_ref, &tx, &in_flight) {
            exit_code = 1;
            break;
        }
    }
    drop(tx);
    let drain_deadline = Instant::now() + EOF_DRAIN_TIMEOUT;
    while in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let mut g = sink_ref
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = g.flush();
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn run_pump(input: &[u8]) -> (i32, String) {
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let code = pump(std::io::Cursor::new(input.to_vec()), sink.clone());
        let s = String::from_utf8(sink.lock().unwrap().clone()).expect("utf8");
        (code, s)
    }

    #[test]
    fn parse_error_gets_reply() {
        let (code, s) = run_pump(b"not-json\n");
        assert_eq!(code, 0);
        assert!(
            s.contains("-32700"),
            "unparseable frame must get a Parse error reply, got: {s}"
        );
    }

    #[test]
    fn batch_array_rejected() {
        let (code, s) = run_pump(b"[1, 2]\n");
        assert_eq!(code, 0);
        assert!(
            s.contains("-32600"),
            "batch array must be explicitly rejected, got: {s}"
        );
    }

    #[test]
    fn non_object_arguments_rejected() {
        let frame = br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"cursor","arguments":42}}"#;
        let mut framed = frame.to_vec();
        framed.push(b'\n');
        let (code, s) = run_pump(&framed);
        assert_eq!(code, 0);
        assert!(
            s.contains("-32602"),
            "non-object arguments must get Invalid params, got: {s}"
        );
    }

    #[test]
    fn clean_eof_exits_zero() {
        let frame = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let mut framed = frame.to_vec();
        framed.push(b'\n');
        let (code, s) = run_pump(&framed);
        assert_eq!(code, 0);
        assert!(s.contains("\"result\":{}"), "ping must answer, got: {s}");
    }

    struct FailWriter;

    impl Write for FailWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    #[test]
    fn dead_client_stops_pump_nonzero() {
        let frame = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let mut framed = frame.to_vec();
        framed.push(b'\n');
        let sink: Arc<Mutex<FailWriter>> = Arc::new(Mutex::new(FailWriter));
        let code = pump(std::io::Cursor::new(framed), sink);
        assert_eq!(code, 1, "broken stdout must stop the pump with code 1");
    }

    struct CountingFailWriter {
        writes: Arc<AtomicUsize>,
    }

    impl Write for CountingFailWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    struct GateReader {
        inner: std::io::Cursor<Vec<u8>>,
        fill_calls: Arc<AtomicUsize>,
        open: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Read for GateReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl BufRead for GateReader {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.fill_calls.fetch_add(1, Ordering::SeqCst) >= 1 {
                let (lock, cvar) = &*self.open;
                let mut opened = lock.lock().unwrap_or_else(|p| p.into_inner());
                while !*opened {
                    let (g, _) = cvar
                        .wait_timeout(opened, Duration::from_secs(10))
                        .unwrap_or_else(|p| p.into_inner());
                    opened = g;
                }
            }
            self.inner.fill_buf()
        }

        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt);
        }
    }

    #[test]
    fn half_open_disconnect_exits_nonzero_without_stdin_eof() {
        let open = Arc::new((Mutex::new(false), Condvar::new()));
        let mut line = br#"{"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"list_windows","arguments":{}}}"#.to_vec();
        line.push(b'\n');
        let reader = GateReader {
            inner: std::io::Cursor::new(line),
            fill_calls: Arc::new(AtomicUsize::new(0)),
            open: open.clone(),
        };
        let writes = Arc::new(AtomicUsize::new(0));
        let sink: Arc<Mutex<CountingFailWriter>> = Arc::new(Mutex::new(CountingFailWriter {
            writes: writes.clone(),
        }));
        let (done_tx, done_rx) = mpsc::channel::<i32>();
        std::thread::spawn(move || {
            let code = pump(reader, sink);
            let _ = done_tx.send(code);
        });
        let t0 = Instant::now();
        while writes.load(Ordering::SeqCst) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "worker must attempt the doomed emit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let code = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("pump must exit on half-open disconnect without stdin EOF");
        assert_eq!(code, 1, "broken stdout must exit 1 on the worker path too");
        assert!(
            !*open.0.lock().unwrap_or_else(|p| p.into_inner()),
            "test must not have opened the stdin gate"
        );
        let (lock, cvar) = &*open;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cvar.notify_all();
    }

    fn dispatch_test_job(in_flight: &Arc<AtomicUsize>, id: i64, tool: &str) -> ToolJob {
        in_flight.fetch_add(1, Ordering::SeqCst);
        let idv = Value::from(id);
        let id_key = serde_json::to_string(&idv).unwrap();
        crate::cancel::register(&id_key);
        ToolJob {
            id: idv,
            id_key,
            params: serde_json::json!({"name": tool, "arguments": {}}),
            modern: false,
        }
    }

    #[test]
    fn panic_keeps_token_releases_admission() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let job = dispatch_test_job(&in_flight, 5001, "cursor");
        let id_key = job.id_key.clone();
        let token = crate::cancel::get(&id_key);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_tool_job_inner(&job, token, |_| panic!("probe panic"))
        }));
        assert!(r.is_err(), "probe closure must unwind");
        assert!(
            crate::cancel::get(&id_key).is_some(),
            "token must survive the panic for the outer emit decision"
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 1);
        crate::cancel::remove(&id_key);
        in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    #[test]
    fn panic_emits_internal_error_and_worker_survives() {
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let client_dead = AtomicBool::new(false);
        let job = dispatch_test_job(&in_flight, 5002, "cursor");
        let id_key = job.id_key.clone();
        run_tool_job(job, &sink, in_flight.clone(), &client_dead, |_| {
            panic!("probe tool panic")
        });
        let out = String::from_utf8(sink.lock().unwrap().clone()).expect("utf8");
        assert!(
            out.contains("-32603") && out.contains("5002"),
            "panic must emit -32603 Internal error for the id, got: {out}"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released after a contained panic"
        );
        assert!(
            crate::cancel::get(&id_key).is_none(),
            "token must be removed after the panic emit decision"
        );
        let job2 = dispatch_test_job(&in_flight, 5003, "cursor");
        let id_key2 = job2.id_key.clone();
        run_tool_job(job2, &sink, in_flight.clone(), &client_dead, |_| {
            Action::Result("{}".to_string())
        });
        let out2 = String::from_utf8(sink.lock().unwrap().clone()).expect("utf8");
        assert!(
            out2.contains("5003") && out2.contains("\"result\":{}"),
            "worker must process the next job after a panic, got: {out2}"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be 0 after each dispatched job"
        );
        assert!(
            crate::cancel::get(&id_key2).is_none(),
            "second token must be removed after normal completion"
        );
    }

    #[test]
    fn panic_after_processed_cancel_sends_no_response() {
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let client_dead = AtomicBool::new(false);
        let job = dispatch_test_job(&in_flight, 5004, "cursor");
        let id_key = job.id_key.clone();
        run_tool_job(job, &sink, in_flight.clone(), &client_dead, |j| {
            crate::cancel::cancel(&serde_json::to_string(&j.id).unwrap());
            panic!("panic after a processed cancel")
        });
        let out = String::from_utf8(sink.lock().unwrap().clone()).expect("utf8");
        assert!(
            out.is_empty(),
            "no -32603 may follow a processed cancel, got: {out}"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released on the cancelled-panic path"
        );
        assert!(
            crate::cancel::get(&id_key).is_none(),
            "token must be removed on the cancelled-panic path"
        );
    }

    #[test]
    fn cancelled_waiter_never_executes_through_dispatch() {
        let _held = lock_input_cancellable().expect("input lock");
        let executed = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let job = dispatch_test_job(&in_flight, 5005, "do");
        let id_key = job.id_key.clone();
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let ex = executed.clone();
        let s2 = sink.clone();
        let f2 = in_flight.clone();
        let h = std::thread::spawn(move || {
            let client_dead = AtomicBool::new(false);
            run_tool_job(job, &s2, f2, &client_dead, |_| {
                ex.store(true, Ordering::SeqCst);
                Action::Result("{}".to_string())
            });
        });
        std::thread::sleep(Duration::from_millis(300));
        crate::cancel::cancel(&id_key);
        h.join().expect("worker thread survives");
        assert!(
            !executed.load(Ordering::SeqCst),
            "cancelled waiter must never execute the body"
        );
        assert!(
            sink.lock().unwrap().is_empty(),
            "cancelled waiter must emit nothing"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released on the waiter-cancel path"
        );
        assert!(
            crate::cancel::get(&id_key).is_none(),
            "token must be removed on the waiter-cancel path"
        );
    }

    struct GateWriter {
        entered: Arc<AtomicBool>,
        open: Arc<AtomicBool>,
        buf: Vec<u8>,
    }

    impl Write for GateWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.entered.store(true, Ordering::SeqCst);
            while !self.open.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.buf.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn admission_covers_emit_eof_cannot_overtake_response() {
        let entered = Arc::new(AtomicBool::new(false));
        let open = Arc::new(AtomicBool::new(false));
        let sink: Arc<Mutex<GateWriter>> = Arc::new(Mutex::new(GateWriter {
            entered: entered.clone(),
            open: open.clone(),
            buf: Vec::new(),
        }));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let job = dispatch_test_job(&in_flight, 5006, "cursor");
        let id_key = job.id_key.clone();
        let s2 = sink.clone();
        let f2 = in_flight.clone();
        let h = std::thread::spawn(move || {
            let client_dead = AtomicBool::new(false);
            run_tool_job(job, &s2, f2, &client_dead, |_| {
                Action::Result("{}".to_string())
            });
        });
        let t0 = Instant::now();
        while !entered.load(Ordering::SeqCst) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "worker must reach the emit"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            1,
            "in_flight must cover the emit; EOF must not overtake the response"
        );
        open.store(true, Ordering::SeqCst);
        h.join().expect("worker finishes after the gate opens");
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released after the emit"
        );
        let out = String::from_utf8(sink.lock().unwrap().buf.clone()).expect("utf8");
        assert!(
            out.contains("5006") && out.contains("\"result\":{}"),
            "response must land after the gate opens, got: {out}"
        );
        assert!(
            crate::cancel::get(&id_key).is_none(),
            "token must be removed after the emit"
        );
    }

    #[test]
    fn dispatch_send_failure_releases_token_and_admission() {
        let (tx, rx) = mpsc::channel::<ToolJob>();
        drop(rx);
        let in_flight = AtomicUsize::new(0);
        let sink: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let v = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6001,
            "method": "tools/call",
            "params": {"name": "cursor", "arguments": {}},
        });
        let stopped = handle_fast(&v, &sink, &tx, &in_flight);
        assert!(!stopped, "send failure is not an inline write failure");
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released on send failure"
        );
        let key = serde_json::to_string(&Value::from(6001)).unwrap();
        assert!(
            crate::cancel::get(&key).is_none(),
            "token must be removed on send failure"
        );
    }

    #[test]
    fn failing_tool_writer_sets_client_dead_with_cleanup() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let job = dispatch_test_job(&in_flight, 4242, "cursor");
        let id_key = job.id_key.clone();
        let client_dead = AtomicBool::new(false);
        let sink: Mutex<FailWriter> = Mutex::new(FailWriter);
        run_tool_job(
            job,
            &sink,
            in_flight.clone(),
            &client_dead,
            production_execute,
        );
        assert!(
            client_dead.load(Ordering::SeqCst),
            "failed tool write must raise the dead-client flag"
        );
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "admission must be released even when the write fails"
        );
        assert!(
            crate::cancel::get(&id_key).is_none(),
            "token must be removed even when the write fails"
        );
    }

    #[test]
    fn pump_eof_exits_zero() {
        let (code, s) =
            run_pump(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}\n");
        assert_eq!(code, 0, "clean EOF must exit 0");
        assert!(s.contains("\"id\":1"), "ping must be answered: {s}");
    }

    #[test]
    fn init_result_carries_usage_instructions() {
        let params = serde_json::json!({"protocolVersion": "2025-11-25"});
        let s = init_result(&params);
        let v: Value = serde_json::from_str(&s).expect("init result must be JSON");
        let ins = v
            .get("instructions")
            .and_then(|x| x.as_str())
            .expect("initialize result must carry instructions");
        assert!(
            ins.lines().count() <= 5,
            "instructions must be at most 5 lines: {ins:?}"
        );
        for tool in ["screenshot", "list_windows", "do", "elements", "ocr"] {
            assert!(ins.contains(tool), "instructions must name the {tool} tool");
        }
        assert!(
            ins.contains("source.x"),
            "instructions must carry the image-to-screen formula"
        );
        assert_eq!(
            v["serverInfo"]["title"],
            Value::from("Puppet Flash"),
            "serverInfo must carry the Flash title: {v}"
        );
        assert_eq!(
            v["capabilities"],
            serde_json::json!({"tools": {"listChanged": false}}),
            "capabilities must advertise tools only: {v}"
        );
    }

    fn elements_args(pairs: &[(&str, Value)]) -> Map<String, Value> {
        let mut m = Map::new();
        for (k, v) in pairs {
            m.insert((*k).to_string(), v.clone());
        }
        m
    }

    #[test]
    fn screenshot_absurd_region_edge_refused() {
        let mut m = Map::new();
        m.insert(
            "region".to_string(),
            Value::from(vec![
                Value::from(0),
                Value::from(0),
                Value::from(9000),
                Value::from(100),
            ]),
        );
        let s = call_screenshot(&m);
        assert!(
            s.contains("8192"),
            "9000px region edge must name the 8192 bound, got: {s}"
        );
    }

    #[test]
    fn screenshot_rejects_unknown_fmt_with_bad_fmt() {
        let mut m = Map::new();
        m.insert(
            "region".to_string(),
            Value::from(vec![
                Value::from(0),
                Value::from(0),
                Value::from(64),
                Value::from(64),
            ]),
        );
        m.insert("fmt".to_string(), Value::from("webp"));
        let s = call_screenshot(&m);
        assert!(
            s.contains("bad_fmt"),
            "an unknown fmt must be the typed bad_fmt refusal, got: {s}"
        );
    }

    #[test]
    fn screenshot_region_i64_extremes_typed_error() {
        let mut m = Map::new();
        m.insert(
            "region".to_string(),
            Value::from(vec![
                Value::from(i64::MIN),
                Value::from(0),
                Value::from(i64::MAX),
                Value::from(100),
            ]),
        );
        let s = call_screenshot(&m);
        assert!(
            s.contains("bad_region"),
            "MIN/MAX region must be a typed bad_region error, got: {s}"
        );
    }

    #[test]
    fn screenshot_region_grabbed_directly() {
        let mut m = Map::new();
        m.insert(
            "region".to_string(),
            Value::from(vec![
                Value::from(0),
                Value::from(0),
                Value::from(200),
                Value::from(100),
            ]),
        );
        let s = call_screenshot(&m);
        let outer: Value = serde_json::from_str(&s).expect("screenshot result is JSON");
        let sc = outer
            .get("structuredContent")
            .expect("screenshot carries structuredContent");
        let (w, h) = (
            sc.get("image")
                .and_then(|i| i.get("w"))
                .and_then(|v| v.as_i64()),
            sc.get("image")
                .and_then(|i| i.get("h"))
                .and_then(|v| v.as_i64()),
        );
        assert_eq!((w, h), (Some(200), Some(100)));
        let note = sc
            .get("capture")
            .and_then(|c| c.get("note"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            note.contains("directly"),
            "region grabs must note the direct GDI rect path, got: {note}"
        );
    }

    #[test]
    fn ocr_rejects_unknown_arg_like_neighbours_and_types_bad_action() {
        let s = call_ocr(&elements_args(&[("bogus", Value::from(1))]));
        assert!(
            s.contains("validation error for call[ocr]"),
            "unknown arg must fail validation, got: {s}"
        );
        assert!(
            s.contains("unexpected_keyword_argument"),
            "unknown arg needs the shared extra-key type, got: {s}"
        );
        let s = call_ocr(&elements_args(&[("action", Value::from("reed"))]));
        assert!(
            s.contains("error: bad_action:"),
            "unknown ocr action must be typed bad_action, got: {s}"
        );
    }

    #[test]
    fn ocr_read_dead_target_is_typed_target_gone_and_watch_needs_target() {
        let s = call_ocr(&elements_args(&[
            ("action", Value::from("read")),
            ("target", serde_json::json!({"hwnd": 1})),
        ]));
        assert!(
            s.contains("target_gone"),
            "dead ocr read target must be target_gone, got: {s}"
        );
        let s = call_ocr(&elements_args(&[
            ("action", Value::from("watch")),
            ("region", serde_json::json!([0, 0, 64, 64])),
        ]));
        assert!(
            s.contains("target_required"),
            "region-only ocr watch must refuse with target_required, got: {s}"
        );
    }

    #[test]
    fn elements_rejects_unknown_arg_like_neighbours() {
        let args = elements_args(&[("title", Value::from("x")), ("bogus", Value::from(1))]);
        let s = call_elements(&args);
        assert!(
            s.contains("validation error for call[elements]"),
            "unknown arg must fail validation, got: {s}"
        );
        assert!(
            s.contains("unexpected_keyword_argument"),
            "unknown arg needs the shared extra-key type, got: {s}"
        );
    }

    #[test]
    fn elements_legacy_hwnd_uses_the_target_lock() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        drop(f);
        let s = call_elements(&elements_args(&[("hwnd", Value::from(hwnd))]));
        assert!(
            s.contains("target_gone"),
            "elements hwnd must route through the target lock, got: {s}"
        );
        assert!(
            !s.contains("bad_window"),
            "the bare-handle legacy path must be gone, got: {s}"
        );
    }

    #[test]
    fn elements_filters_page_and_reuse_the_unfiltered_cache() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        let payload = |args: &[(&str, Value)]| -> Value {
            let s = call_elements(&elements_args(args));
            let outer: Value = serde_json::from_str(&s).expect("elements JSON");
            outer
                .get("structuredContent")
                .cloned()
                .expect("elements structuredContent")
        };
        let all = payload(&[("hwnd", Value::from(hwnd))]);
        let entries = all["elements"].as_array().expect("elements").clone();
        assert!(entries.len() >= 3);
        let roles: Vec<String> = entries
            .iter()
            .filter_map(|e| e["role"].as_str().map(str::to_string))
            .collect();
        let target_role = roles
            .iter()
            .find(|r| roles.iter().filter(|x| x == r).count() >= 2)
            .cloned()
            .unwrap_or_else(|| roles[0].clone());
        let filtered = payload(&[
            ("hwnd", Value::from(hwnd)),
            ("role", Value::from(target_role.clone())),
        ]);
        let first = filtered["elements"]
            .as_array()
            .expect("filtered elements")
            .clone();
        assert!(first.iter().all(|e| e["role"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains(&target_role.to_lowercase())));
        assert_eq!(filtered["matched"], Value::from(first.len() as i64));
        assert_eq!(
            filtered["filters"]["role"],
            Value::from(target_role.clone())
        );
        let second = payload(&[
            ("hwnd", Value::from(hwnd)),
            ("role", Value::from(target_role)),
            ("offset", Value::from(1)),
        ]);
        let tail = second["elements"].as_array().expect("page 2").clone();
        assert_eq!(tail.len(), first.len().saturating_sub(1));
        assert_eq!(
            tail.first().map(|e| e["path"].clone()),
            first.get(1).map(|e| e["path"].clone())
        );
        let other = payload(&[
            ("hwnd", Value::from(hwnd)),
            ("role", Value::from("Button")),
            ("offset", Value::from(1)),
        ]);
        assert_eq!(
            other["elements"].as_array().map(|a| a.len()),
            Some(0),
            "a previous filter must not leak through the cache"
        );
        let offscreen = payload(&[("hwnd", Value::from(hwnd)), ("visible", Value::from(false))]);
        assert_eq!(offscreen["elements"].as_array().map(|a| a.len()), Some(0));
        assert_eq!(offscreen["empty"], Value::from(true));
        let r: Vec<i64> = entries[0]["rect"]
            .as_array()
            .expect("rect")
            .iter()
            .map(|v| v.as_i64().expect("int edge"))
            .collect();
        let region = payload(&[
            ("hwnd", Value::from(hwnd)),
            (
                "region",
                serde_json::json!([r[0], r[1], r[0] + r[2], r[1] + r[3]]),
            ),
        ]);
        let in_region = region["elements"].as_array().expect("region elements");
        assert!(in_region.iter().any(|e| e["path"] == entries[0]["path"]));
    }

    #[test]
    fn do_compact_projects_results_and_keeps_the_default_shape() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd_i64();
        let mut m = Map::new();
        m.insert(
            "actions".to_string(),
            serde_json::json!([{"type": "key", "name": "a"}]),
        );
        m.insert("target".to_string(), serde_json::json!({"hwnd": hwnd}));
        m.insert("dry_run".to_string(), Value::from(true));
        let full: Value = serde_json::from_str(&call_do(&m)).expect("do JSON");
        let full_sc = full.get("structuredContent").expect("structuredContent");
        assert!(full_sc.get("compact").is_none());
        assert!(
            full_sc["results"][0].get("mode").is_some(),
            "default output keeps mode: {full_sc}"
        );
        m.insert("compact".to_string(), Value::from(true));
        let compact: Value = serde_json::from_str(&call_do(&m)).expect("do JSON");
        let sc = compact.get("structuredContent").expect("structuredContent");
        assert_eq!(sc["compact"], Value::from(true));
        assert!(
            sc["results"][0].get("mode").is_some(),
            "compact keeps the safety context: {sc}"
        );
        assert!(sc["results"][0].get("candidates").is_none());
        assert!(sc["results"][0].get("type").is_some());
        assert!(sc["results"][0].get("index").is_some());
    }

    #[test]
    fn elements_rejects_overflow_hwnd_with_shared_error() {
        let v = serde_json::json!("9223372036854775808");
        let s = call_elements(&elements_args(&[("hwnd", v.clone())]));
        assert!(
            s.contains("validation error for call[elements]"),
            "overflow hwnd must fail validation, got: {s}"
        );
        assert!(
            s.contains("does not fit in i64") && s.contains("int_parsing"),
            "overflow hwnd needs the shared range message, got: {s}"
        );
    }

    #[test]
    fn do_lite_schema_declares_only_lite_verbs() {
        let t: Value = serde_json::from_str(crate::schemas::TOOL_DO).expect("TOOL_DO JSON");
        let actions = &t["inputSchema"]["properties"]["actions"];
        assert_eq!(
            actions.get("maxItems"),
            Some(&Value::from(256)),
            "the action cap must be declared, not only enforced at runtime"
        );
        let variants = actions["items"]["oneOf"]
            .as_array()
            .expect("do.actions.items.oneOf");
        let names: Vec<&str> = variants
            .iter()
            .filter_map(|v| v["properties"]["type"]["const"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "invoke",
                "click",
                "type",
                "key",
                "set_value",
                "move_window",
                "resize_window",
                "wait_for"
            ],
            "do must declare exactly the lite verbs"
        );
        let ty = variants
            .iter()
            .find(|v| v["properties"]["type"]["const"].as_str() == Some("type"))
            .expect("a type action variant");
        let ty_props = ty["properties"].as_object().expect("type properties");
        assert!(
            ty_props.contains_key("text"),
            "type must declare text: {ty}"
        );
        assert!(
            ty_props.contains_key("element"),
            "type must declare the element argument its refusal path reads: {ty}"
        );
    }

    #[test]
    fn do_action_variants_declare_honored_fields_and_reject_typos() {
        let t: Value = serde_json::from_str(crate::schemas::TOOL_DO).expect("TOOL_DO JSON");
        let variants = t["inputSchema"]["properties"]["actions"]["items"]["oneOf"]
            .as_array()
            .expect("do.actions.items.oneOf");
        for v in variants {
            assert_eq!(
                v.get("additionalProperties"),
                Some(&Value::from(false)),
                "an action variant must reject unknown keys: {v}"
            );
            let typ = v["properties"]["type"]["const"].as_str().unwrap_or("");
            assert!(
                v["properties"].get("delivery").is_some(),
                "{typ} must declare delivery"
            );
        }
        let by = |name: &str| {
            variants
                .iter()
                .find(|v| v["properties"]["type"]["const"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("{name} variant"))
        };
        assert!(by("click")["properties"].get("hover").is_some());
        assert_eq!(
            by("key")["properties"]["verify"].get("default"),
            Some(&Value::from(true))
        );
        assert!(by("invoke")["properties"].get("fallback").is_some());
        assert!(by("wait_for")["properties"].get("poll_ms").is_some());
    }

    #[test]
    fn do_action_schema_covers_every_handler_read() {
        let t: Value = serde_json::from_str(crate::schemas::TOOL_DO).expect("TOOL_DO JSON");
        let variants = t["inputSchema"]["properties"]["actions"]["items"]["oneOf"]
            .as_array()
            .expect("do.actions.items.oneOf");
        let by = |name: &str| {
            variants
                .iter()
                .find(|v| v["properties"]["type"]["const"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("{name} variant"))
        };
        let expect: &[(&str, &[&str])] = &[
            (
                "invoke",
                &[
                    "element",
                    "index",
                    "expect_fp",
                    "state",
                    "fallback",
                    "delivery",
                ],
            ),
            (
                "click",
                &[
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
            ),
            ("type", &["text", "element", "delivery"]),
            (
                "key",
                &["name", "hold_ms", "repeat", "gap_ms", "verify", "delivery"],
            ),
            ("set_value", &["element", "text", "expect_fp", "delivery"]),
            ("move_window", &["x", "y", "delivery"]),
            ("resize_window", &["width", "height", "delivery"]),
            (
                "wait_for",
                &[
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
            ),
        ];
        for (typ, keys) in expect {
            let props = by(typ)["properties"].as_object().expect("properties");
            for k in *keys {
                assert!(
                    props.contains_key(*k),
                    "{typ} schema must declare handler-read {k}"
                );
            }
            for k in props.keys() {
                assert!(
                    k == "type" || keys.contains(&k.as_str()),
                    "{typ} schema declares {k}, which the handler contract does not name"
                );
            }
        }
        let root = t["inputSchema"]["properties"]
            .as_object()
            .expect("do properties");
        for k in [
            "focus_guard",
            "compact",
            "settle_ms",
            "dry_run",
            "target",
            "actions",
        ] {
            assert!(root.contains_key(k), "do schema must declare {k}");
        }
    }

    #[test]
    fn do_wait_for_action_schema_declares_expect_fp() {
        let t: Value = serde_json::from_str(crate::schemas::TOOL_DO).expect("TOOL_DO JSON");
        let variants = t["inputSchema"]["properties"]["actions"]["items"]["oneOf"]
            .as_array()
            .expect("do.actions.items.oneOf");
        let wf = variants
            .iter()
            .find(|v| v["properties"]["type"]["const"].as_str() == Some("wait_for"))
            .expect("a wait_for action variant");
        let props = wf["properties"].as_object().expect("wait_for properties");
        assert!(
            props.contains_key("expect_fp"),
            "the wait_for schema must declare expect_fp: {wf}"
        );
        assert!(
            props.contains_key("element") && props.contains_key("state"),
            "the wait_for schema must keep element and state: {wf}"
        );
    }

    #[test]
    fn tool_descriptions_are_single_sentences() {
        for (raw, name) in [
            (crate::schemas::TOOL_ELEMENTS, "elements"),
            (crate::schemas::TOOL_SCREENSHOT, "screenshot"),
            (crate::schemas::TOOL_LIST_WINDOWS, "list_windows"),
            (crate::schemas::TOOL_DO, "do"),
            (crate::schemas::TOOL_OCR, "ocr"),
        ] {
            let t: Value = serde_json::from_str(raw).expect("tool schema JSON");
            assert_eq!(t["name"], Value::from(name));
            let d = t["description"].as_str().expect("description");
            let sentences = d.matches('.').count();
            assert_eq!(sentences, 1, "{name} description must be one sentence: {d}");
            assert!(
                d.ends_with('.'),
                "{name} description must end with a period: {d}"
            );
        }
        let lw: Value =
            serde_json::from_str(crate::schemas::TOOL_LIST_WINDOWS).expect("list_windows");
        assert!(
            lw["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .is_empty(),
            "list_windows takes no arguments in the lite surface"
        );
    }

    #[test]
    fn elements_tool_schema_has_expected_input_schema() {
        let t: Value = serde_json::from_str(crate::schemas::TOOL_ELEMENTS)
            .expect("TOOL_ELEMENTS must be JSON");
        assert_eq!(t.get("name").and_then(|v| v.as_str()), Some("elements"));
        let props = t
            .get("inputSchema")
            .and_then(|s| s.get("properties"))
            .and_then(|p| p.as_object())
            .expect("elements inputSchema.properties");
        for k in [
            "title", "hwnd", "detail", "role", "name", "visible", "region",
        ] {
            assert!(props.contains_key(k), "elements schema needs {k}");
        }
        assert_eq!(
            t.get("inputSchema")
                .and_then(|s| s.get("additionalProperties")),
            Some(&Value::from(false))
        );
        assert_eq!(props["detail"].get("default"), Some(&Value::from(false)));
    }

    #[test]
    fn upgrade_args_are_declared_optional() {
        let shot: Value =
            serde_json::from_str(crate::schemas::TOOL_SCREENSHOT).expect("TOOL_SCREENSHOT JSON");
        let sp = shot["inputSchema"]["properties"]
            .as_object()
            .expect("screenshot properties");
        for k in ["element", "expect_fp"] {
            assert!(sp.contains_key(k), "screenshot schema needs {k}");
            assert_eq!(
                sp[k].get("default"),
                Some(&Value::Null),
                "{k} must default to null"
            );
        }
        let d: Value = serde_json::from_str(crate::schemas::TOOL_DO).expect("TOOL_DO JSON");
        let dp = d["inputSchema"]["properties"]
            .as_object()
            .expect("do properties");
        assert_eq!(dp["compact"].get("default"), Some(&Value::from(false)));
    }

    fn elements_payload(args: &Map<String, Value>) -> Value {
        let out = call_elements(args);
        let outer: Value = serde_json::from_str(&out).expect("outer frame");
        outer
            .get("structuredContent")
            .cloned()
            .expect("structuredContent is the elements object")
    }

    #[test]
    fn elements_live_offscreen_fixture_lists_edit_and_ok() {
        let _g = crate::fixture::desktop();
        let fg_before = crate::fixture::foreground_now();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd() as i64;
        let payload = elements_payload(&elements_args(&[("hwnd", Value::from(hwnd))]));
        assert_eq!(payload.get("uia_available"), Some(&Value::from(true)));
        let els = payload
            .get("elements")
            .and_then(|v| v.as_array())
            .expect("elements");
        assert!(
            !els.is_empty(),
            "offscreen fixture must list a non-empty element list"
        );
        let has_edit = els
            .iter()
            .any(|e| e.get("role").and_then(|v| v.as_str()) == Some("Edit"));
        let has_ok = els.iter().any(|e| {
            e.get("name").and_then(|v| v.as_str()) == Some("OK")
                && e.get("role").and_then(|v| v.as_str()) == Some("Button")
        });
        assert!(
            has_edit,
            "element list must contain the EDIT control, got: {payload}"
        );
        assert!(
            has_ok,
            "element list must contain the OK button, got: {payload}"
        );
        for e in els {
            let o = e.as_object().expect("entry object");
            assert!(
                o.contains_key("ref"),
                "compact entry must carry ref, got: {o:?}"
            );
            assert!(
                !o["ref"].as_str().unwrap_or("").is_empty(),
                "ref must be populated"
            );
            for k in crate::shot::COMPACT_ELEMENT_KEYS {
                assert!(
                    o.contains_key(k),
                    "compact entry must carry {k}, got: {o:?}"
                );
            }
            assert!(!o.contains_key("win"), "compact default must omit win");
        }
        let backend = payload
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            backend == "uia" || backend == "win32",
            "backend must be uia or the deterministic win32 fallback, got: {backend} in {payload}"
        );
        crate::fixture::check_foreground_left_clean(hwnd, fg_before, "elements");
        println!("ELEMENTS_COMPACT_FIXTURE_JSON={payload}");
    }

    #[test]
    fn elements_marks_a_control_without_a_rect_offscreen() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd() as i64;
        for child in [f.edit(), f.edit_ro(), f.button()] {
            let collapsed = unsafe {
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
            assert_ne!(collapsed, 0, "collapse a fixture child");
        }
        let entry = {
            let t0 = std::time::Instant::now();
            loop {
                let p = elements_payload(&elements_args(&[("hwnd", Value::from(hwnd))]));
                let found = p
                    .get("elements")
                    .and_then(|v| v.as_array())
                    .and_then(|els| {
                        els.iter()
                            .find(|e| e.get("offscreen") == Some(&Value::from(true)))
                            .cloned()
                    });
                if let Some(e) = found {
                    break e;
                }
                if t0.elapsed() > std::time::Duration::from_secs(10) {
                    panic!("no zero-area entry appeared in elements: {p}");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        assert_eq!(
            entry.get("offscreen"),
            Some(&Value::from(true)),
            "a control with no rect must be flagged offscreen, got: {entry}"
        );
        assert!(
            entry.get("rect").and_then(|r| r.as_array()).is_some(),
            "rect stays present for shape stability: {entry}"
        );
        let w = entry["rect"][2].as_i64().unwrap_or(-1);
        let h = entry["rect"][3].as_i64().unwrap_or(-1);
        assert!(
            w <= 0 || h <= 0,
            "the flagged entry must really have no area, got: {entry}"
        );
        println!("ELEMENTS_OFFSCREEN_FLAG_OK entry={entry}");
    }

    #[test]
    fn elements_live_detail_keeps_win() {
        let _g = crate::fixture::desktop();
        let f = crate::fixture::Fixture::new();
        let hwnd = f.hwnd() as i64;
        let payload = elements_payload(&elements_args(&[
            ("hwnd", Value::from(hwnd)),
            ("detail", Value::from(true)),
        ]));
        let els = payload
            .get("elements")
            .and_then(|v| v.as_array())
            .expect("elements");
        assert!(!els.is_empty());
        let first = els[0].as_object().expect("entry");
        assert_eq!(
            first.get("win").and_then(|v| v.as_i64()),
            Some(hwnd),
            "detail must keep raw win"
        );
        println!("ELEMENTS_DETAIL_FIXTURE_JSON={payload}");
    }
}
