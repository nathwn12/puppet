use crate::cap::{bitblt_grab, pillow_resample, Img, ResF};
use crate::shot::capture_window;
use crate::target::{TargetLock, TargetSpec};
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};

pub const OCR_BACKEND: &str = "windows.media.ocr";
pub const MAX_WATCHERS: usize = 16;
pub const MAX_RING: usize = 64;
pub const MIN_INTERVAL_MS: u64 = 100;
pub const MAX_INTERVAL_MS: u64 = 60_000;
pub const MAX_WAIT_MS: u64 = 300_000;
pub const MAX_OCR_LINES: usize = 512;
pub const MAX_OCR_WORDS_PER_LINE: usize = 128;
pub const MAX_OCR_TEXT_CHARS: usize = 65_536;
const MAX_GRAB_EDGE: i64 = 8192;
const OCR_TIMEOUT_DEFAULT_MS: u64 = 15_000;
const OCR_TIMEOUT_MIN_MS: u64 = 50;
const OCR_TIMEOUT_MAX_MS: u64 = 120_000;

pub struct OcrArgs {
    pub action: String,
    pub target: Option<Value>,
    pub window: Option<String>,
    pub region: Option<[i64; 4]>,
    pub language: Option<String>,
    pub id: Option<String>,
    pub interval_ms: i64,
    pub ring_size: i64,
    pub timeout_ms: i64,
    pub since_seq: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WordData {
    pub text: String,
    pub rect: [f64; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub struct LineData {
    pub text: String,
    pub words: Vec<WordData>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OcrData {
    pub text: String,
    pub lines: Vec<LineData>,
    pub text_angle: Option<f64>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub seq: u64,
    pub frame_hash: String,
    pub width: i32,
    pub height: i32,
    pub captured_ms: u64,
    pub data: OcrData,
}

#[derive(Clone, Debug)]
struct EngineInfo {
    language: String,
    languages: Vec<String>,
    max_image_dimension: u32,
    fallback: bool,
}

struct EngineSlot {
    key: String,
    info: EngineInfo,
    engine: OcrEngine,
}

#[derive(Default)]
struct WorkerState {
    slot: Option<EngineSlot>,
}

enum WorkerMsg {
    Probe {
        language: Option<String>,
        reply: mpsc::Sender<Result<EngineInfo, String>>,
    },
    Recognize {
        img: Img,
        language: Option<String>,
        reply: mpsc::Sender<Result<(OcrData, EngineInfo), String>>,
    },
}

static WORKER: LazyLock<Mutex<Option<mpsc::Sender<WorkerMsg>>>> =
    LazyLock::new(|| Mutex::new(None));

struct WatcherLive {
    seq: u64,
    frames_seen: u64,
    ocr_runs: u64,
    skipped_frames: u64,
    ring: VecDeque<Record>,
    status: String,
    error: Option<String>,
}

impl WatcherLive {
    fn new() -> Self {
        Self {
            seq: 0,
            frames_seen: 0,
            ocr_runs: 0,
            skipped_frames: 0,
            ring: VecDeque::new(),
            status: "running".to_string(),
            error: None,
        }
    }
}

struct WatcherShared {
    live: Mutex<WatcherLive>,
    cv: Condvar,
}

struct WatcherEntry {
    id: String,
    seq_id: u64,
    hwnd: i64,
    pid: u32,
    exe: String,
    title: String,
    region: Option<[i64; 4]>,
    language: Option<String>,
    interval_ms: u64,
    ring_size: usize,
    stop: Arc<AtomicBool>,
    shared: Arc<WatcherShared>,
}

static WATCHERS: LazyLock<Mutex<HashMap<String, Arc<WatcherEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_WATCHER: AtomicU64 = AtomicU64::new(0);

fn parse_ocr_timeout(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(OCR_TIMEOUT_MIN_MS, OCR_TIMEOUT_MAX_MS))
        .unwrap_or(OCR_TIMEOUT_DEFAULT_MS);
    Duration::from_millis(ms)
}

fn ocr_timeout_limit() -> Duration {
    parse_ocr_timeout(std::env::var("PUPPET_OCR_TIMEOUT_MS").ok().as_deref())
}

fn recognition_timeout_error(limit: Duration) -> String {
    format!(
        "error: ocr_timeout: OCR recognition did not return within {}ms; the worker may be stuck on a previous frame",
        limit.as_millis()
    )
}

pub fn frame_hash(img: &Img) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in (img.w as u32)
        .to_le_bytes()
        .into_iter()
        .chain((img.h as u32).to_le_bytes())
        .chain(img.px.iter().copied())
    {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

pub fn intersect_rect(capture: [i64; 4], region: Option<[i64; 4]>) -> Option<[i64; 4]> {
    let (cx0, cy0, cx1, cy1) = (capture[0], capture[1], capture[2], capture[3]);
    let (x0, y0, x1, y1) = match region {
        Some(r) => (cx0.max(r[0]), cy0.max(r[1]), cx1.min(r[2]), cy1.min(r[3])),
        None => (cx0, cy0, cx1, cy1),
    };
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some([x0, y0, x1, y1])
    }
}

pub fn crop_img(img: &Img, capture: [i64; 4], crop: [i64; 4]) -> Option<Img> {
    let bx0 = usize::try_from(crop[0] - capture[0]).ok()?;
    let by0 = usize::try_from(crop[1] - capture[1]).ok()?;
    let bx1 = usize::try_from(crop[2] - capture[0]).ok()?;
    let by1 = usize::try_from(crop[3] - capture[1]).ok()?;
    if bx1 <= bx0 || by1 <= by0 || bx1 > img.w as usize || by1 > img.h as usize {
        return None;
    }
    let (sw, cw, ch) = (img.w as usize, bx1 - bx0, by1 - by0);
    let mut px = vec![0u8; cw * ch * 3];
    for y in 0..ch {
        let s = ((by0 + y) * sw + bx0) * 3;
        let d = y * cw * 3;
        px[d..d + cw * 3].copy_from_slice(&img.px[s..s + cw * 3]);
    }
    Some(Img {
        w: cw as i32,
        h: ch as i32,
        px,
    })
}

pub fn rgb_to_bgra(img: &Img) -> Vec<u8> {
    let mut out = Vec::with_capacity(img.w.max(0) as usize * img.h.max(0) as usize * 4);
    for px in img.px.chunks_exact(3) {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
        out.push(255);
    }
    out
}

pub fn fit_to_max_dimension(img: &Img, max_dim: u32) -> Option<Img> {
    if max_dim == 0 || img.w <= 0 || img.h <= 0 {
        return None;
    }
    let long = img.w.max(img.h) as u32;
    if long <= max_dim {
        return None;
    }
    let scale = max_dim as f64 / long as f64;
    let w = ((img.w as f64 * scale).round() as i32).max(1);
    let h = ((img.h as f64 * scale).round() as i32).max(1);
    Some(pillow_resample(img, w, h, ResF::Bilinear))
}

fn truncate_chars(s: &str, max: usize) -> (String, bool) {
    if s.chars().count() <= max {
        return (s.to_string(), false);
    }
    (s.chars().take(max).collect(), true)
}

pub fn finalize_ocr_data(
    text: String,
    text_angle: Option<f64>,
    line_total: usize,
    lines: Vec<LineData>,
    word_truncated: bool,
) -> OcrData {
    let truncated = word_truncated || line_total > lines.len();
    normalize_data(OcrData {
        text,
        lines,
        text_angle,
        truncated,
    })
}

pub fn normalize_data(mut data: OcrData) -> OcrData {
    let (text, text_truncated) = truncate_chars(&data.text, MAX_OCR_TEXT_CHARS);
    let mut truncated = data.truncated || text_truncated;
    data.text = text;
    if data.lines.len() > MAX_OCR_LINES {
        data.lines.truncate(MAX_OCR_LINES);
        truncated = true;
    }
    for line in &mut data.lines {
        let (lt, lt_trunc) = truncate_chars(&line.text, 4096);
        line.text = lt;
        truncated |= lt_trunc;
        if line.words.len() > MAX_OCR_WORDS_PER_LINE {
            line.words.truncate(MAX_OCR_WORDS_PER_LINE);
            truncated = true;
        }
        for word in &mut line.words {
            let (wt, wt_trunc) = truncate_chars(&word.text, 256);
            word.text = wt;
            truncated |= wt_trunc;
        }
    }
    data.truncated = truncated;
    data
}

pub fn push_record(ring: &mut VecDeque<Record>, cap: usize, rec: Record) {
    let cap = cap.clamp(1, MAX_RING);
    while ring.len() >= cap {
        ring.pop_front();
    }
    ring.push_back(rec);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn record_json(rec: &Record) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("seq".to_string(), Value::from(rec.seq));
    m.insert(
        "frame_hash".to_string(),
        Value::from(rec.frame_hash.clone()),
    );
    m.insert("width".to_string(), Value::from(rec.width));
    m.insert("height".to_string(), Value::from(rec.height));
    m.insert("captured_ms".to_string(), Value::from(rec.captured_ms));
    m.insert("text".to_string(), Value::from(rec.data.text.clone()));
    m.insert(
        "text_angle".to_string(),
        match rec.data.text_angle {
            Some(a) => Value::from(a),
            None => Value::Null,
        },
    );
    m.insert("truncated".to_string(), Value::from(rec.data.truncated));
    let lines: Vec<Value> = rec
        .data
        .lines
        .iter()
        .map(|line| {
            let mut lm = Map::new();
            lm.insert("text".to_string(), Value::from(line.text.clone()));
            let words: Vec<Value> = line
                .words
                .iter()
                .map(|w| {
                    let mut wm = Map::new();
                    wm.insert("text".to_string(), Value::from(w.text.clone()));
                    wm.insert(
                        "rect".to_string(),
                        Value::from(w.rect.iter().map(|v| Value::from(*v)).collect::<Vec<_>>()),
                    );
                    Value::Object(wm)
                })
                .collect();
            lm.insert("words".to_string(), Value::Array(words));
            Value::Object(lm)
        })
        .collect();
    m.insert("lines".to_string(), Value::Array(lines));
    m
}

fn engine_json(info: &EngineInfo) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("backend".to_string(), Value::from(OCR_BACKEND));
    m.insert("language".to_string(), Value::from(info.language.clone()));
    m.insert("languages".to_string(), Value::from(info.languages.clone()));
    m.insert(
        "max_image_dimension".to_string(),
        Value::from(info.max_image_dimension as i64),
    );
    m.insert("fallback".to_string(), Value::from(info.fallback));
    m
}

fn source_json(
    kind: &str,
    rect: [i64; 4],
    hwnd: Option<i64>,
    pid: Option<u32>,
    exe: Option<&str>,
    title: Option<&str>,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("kind".to_string(), Value::from(kind));
    m.insert("x".to_string(), Value::from(rect[0]));
    m.insert("y".to_string(), Value::from(rect[1]));
    m.insert(
        "w".to_string(),
        Value::from(rect[2].saturating_sub(rect[0])),
    );
    m.insert(
        "h".to_string(),
        Value::from(rect[3].saturating_sub(rect[1])),
    );
    if let Some(h) = hwnd {
        m.insert("hwnd".to_string(), Value::from(h));
    }
    if let Some(p) = pid {
        m.insert("pid".to_string(), Value::from(p as i64));
    }
    if let Some(e) = exe {
        m.insert("exe".to_string(), Value::from(e));
    }
    if let Some(t) = title {
        m.insert("title".to_string(), Value::from(t));
    }
    m
}

fn hold_telemetry() -> (i64, (i64, i64)) {
    let fg = unsafe { GetForegroundWindow() as i64 };
    let mut pt = POINT { x: 0, y: 0 };
    let cur = unsafe {
        if GetCursorPos(&mut pt) != 0 {
            (pt.x as i64, pt.y as i64)
        } else {
            (-1, -1)
        }
    };
    (fg, cur)
}

fn worker_sender() -> Result<mpsc::Sender<WorkerMsg>, String> {
    let mut g = WORKER.lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        std::thread::Builder::new()
            .name("puppet-ocr-worker".to_string())
            .spawn(move || {
                unsafe {
                    let _ = RoInitialize(RO_INIT_MULTITHREADED);
                }
                let mut state = WorkerState::default();
                while let Ok(msg) = rx.recv() {
                    match msg {
                        WorkerMsg::Probe { language, reply } => {
                            let r = ensure_slot(&mut state, language.as_deref())
                                .map(|s| s.info.clone());
                            let _ = reply.send(r);
                        }
                        WorkerMsg::Recognize {
                            img,
                            language,
                            reply,
                        } => {
                            let r = recognize_job(&mut state, language.as_deref(), &img);
                            let _ = reply.send(r);
                        }
                    }
                }
            })
            .map_err(|e| format!("error: ocr_unavailable: cannot start OCR worker: {e}"))?;
        *g = Some(tx);
    }
    Ok(g.as_ref().unwrap().clone())
}

enum RecognitionOutcome {
    Done(OcrData, EngineInfo),
    Cancelled,
    Stopped,
}

fn recognize_wait(
    img: Img,
    language: Option<String>,
    timeout: Duration,
    token: Option<Arc<AtomicBool>>,
    stop: Option<&AtomicBool>,
) -> Result<RecognitionOutcome, String> {
    let tx = worker_sender()?;
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx
        .send(WorkerMsg::Recognize {
            img,
            language,
            reply: reply_tx,
        })
        .is_err()
    {
        return Err("error: ocr_unavailable: OCR worker is not running".to_string());
    }
    let deadline = Instant::now() + timeout;
    loop {
        if stop.is_some_and(|s| s.load(Ordering::SeqCst)) {
            return Ok(RecognitionOutcome::Stopped);
        }
        if token.as_ref().is_some_and(|t| t.load(Ordering::SeqCst)) {
            return Ok(RecognitionOutcome::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(recognition_timeout_error(timeout));
        }
        let slice = Duration::from_millis(10).min(deadline - now);
        match reply_rx.recv_timeout(slice) {
            Ok(Ok((data, info))) => return Ok(RecognitionOutcome::Done(data, info)),
            Ok(Err(e)) => return Err(e),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err("error: ocr_unavailable: OCR worker ended without a result".to_string())
            }
        }
    }
}

fn probe_engine(language: Option<String>) -> Result<EngineInfo, String> {
    let tx = worker_sender()?;
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx
        .send(WorkerMsg::Probe {
            language,
            reply: reply_tx,
        })
        .is_err()
    {
        return Err("error: ocr_unavailable: OCR worker is not running".to_string());
    }
    let deadline = Instant::now() + ocr_timeout_limit();
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err("error: ocr_timeout: OCR engine probe did not return in time".to_string());
        }
        let slice = Duration::from_millis(10).min(deadline - now);
        match reply_rx.recv_timeout(slice) {
            Ok(r) => return r,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(
                    "error: ocr_unavailable: OCR worker ended without a probe result".to_string(),
                )
            }
        }
    }
}

fn list_languages() -> Result<Vec<String>, String> {
    let view = OcrEngine::AvailableRecognizerLanguages().map_err(|e| {
        format!("error: ocr_unavailable: cannot list native OCR recognizer languages: {e}")
    })?;
    let n = view.Size().map_err(|e| {
        format!("error: ocr_unavailable: cannot size native OCR recognizer languages: {e}")
    })?;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let lang = view.GetAt(i).map_err(|e| {
            format!("error: ocr_unavailable: cannot read native OCR recognizer language {i}: {e}")
        })?;
        let tag = lang.LanguageTag().map_err(|e| {
            format!("error: ocr_unavailable: cannot read native OCR language tag {i}: {e}")
        })?;
        out.push(tag.to_string_lossy());
    }
    Ok(out)
}

fn create_slot(requested: Option<&str>, key: &str) -> Result<EngineSlot, String> {
    let languages = list_languages()?;
    let available = if languages.is_empty() {
        "none".to_string()
    } else {
        languages.join(", ")
    };
    if let Some(tag) = requested {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            return Err(
                "error: ocr_language: language must be a non-empty BCP-47 tag; omit it to use the user profile languages".to_string(),
            );
        }
        let installed = languages
            .iter()
            .find(|l| l.eq_ignore_ascii_case(trimmed))
            .cloned();
        let Some(canonical) = installed else {
            return Err(format!(
                "error: ocr_language: language '{trimmed}' is not installed for native OCR; available: [{available}]; omit language to use the user profile or fall back to the first installed recognizer"
            ));
        };
        let h = HSTRING::from(canonical.as_str());
        let lang = Language::CreateLanguage(&h).map_err(|e| {
            format!(
                "error: ocr_language: cannot create language '{canonical}': {e}; available: [{available}]"
            )
        })?;
        let engine = OcrEngine::TryCreateFromLanguage(&lang).map_err(|e| {
            format!(
                "error: ocr_language: cannot create OCR engine for '{canonical}': {e}; available: [{available}]"
            )
        })?;
        let max_image_dimension = OcrEngine::MaxImageDimension().unwrap_or(0);
        return Ok(EngineSlot {
            key: key.to_string(),
            info: EngineInfo {
                language: canonical,
                languages,
                max_image_dimension,
                fallback: false,
            },
            engine,
        });
    }
    match OcrEngine::TryCreateFromUserProfileLanguages() {
        Ok(engine) => {
            let language = engine
                .RecognizerLanguage()
                .and_then(|l| l.LanguageTag())
                .map(|h| h.to_string_lossy())
                .unwrap_or_else(|_| "unknown".to_string());
            let max_image_dimension = OcrEngine::MaxImageDimension().unwrap_or(0);
            Ok(EngineSlot {
                key: key.to_string(),
                info: EngineInfo {
                    language,
                    languages,
                    max_image_dimension,
                    fallback: false,
                },
                engine,
            })
        }
        Err(profile_err) => {
            let Some(first) = languages.first().cloned() else {
                return Err(format!(
                    "error: ocr_unavailable: no native OCR recognizer language is installed (user profile engine failed: {profile_err}); install a Windows OCR language pack"
                ));
            };
            let h = HSTRING::from(first.as_str());
            let lang = Language::CreateLanguage(&h).map_err(|e| {
                format!(
                    "error: ocr_unavailable: user profile OCR engine failed ({profile_err}) and fallback language '{first}' could not be created: {e}"
                )
            })?;
            let engine = OcrEngine::TryCreateFromLanguage(&lang).map_err(|e| {
                format!(
                    "error: ocr_unavailable: user profile OCR engine failed ({profile_err}) and fallback language '{first}' failed: {e}"
                )
            })?;
            let max_image_dimension = OcrEngine::MaxImageDimension().unwrap_or(0);
            Ok(EngineSlot {
                key: key.to_string(),
                info: EngineInfo {
                    language: first,
                    languages,
                    max_image_dimension,
                    fallback: true,
                },
                engine,
            })
        }
    }
}

fn slot_key(language: Option<&str>) -> String {
    language
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn ensure_slot<'a>(
    state: &'a mut WorkerState,
    language: Option<&str>,
) -> Result<&'a mut EngineSlot, String> {
    let key = slot_key(language);
    let reuse = state.slot.as_ref().is_some_and(|s| s.key == key);
    if reuse {
        return Ok(state.slot.as_mut().unwrap());
    }
    let slot = create_slot(language, &key)?;
    state.slot = Some(slot);
    Ok(state.slot.as_mut().unwrap())
}

fn recognize_job(
    state: &mut WorkerState,
    language: Option<&str>,
    img: &Img,
) -> Result<(OcrData, EngineInfo), String> {
    if img.w <= 0 || img.h <= 0 {
        return Err("error: empty_crop: OCR image has no pixels".to_string());
    }
    let slot = ensure_slot(state, language)?;
    let engine = slot.engine.clone();
    let info = slot.info.clone();
    let fitted;
    let src = match fit_to_max_dimension(img, info.max_image_dimension) {
        Some(f) => {
            fitted = f;
            &fitted
        }
        None => img,
    };
    let data = recognize_with_engine(&engine, src)?;
    Ok((normalize_data(data), info))
}

fn recognize_with_engine(engine: &OcrEngine, img: &Img) -> Result<OcrData, String> {
    let bgra = rgb_to_bgra(img);
    let writer = DataWriter::new().map_err(|e| {
        format!("error: ocr_unavailable: cannot allocate native OCR pixel writer: {e}")
    })?;
    writer
        .WriteBytes(&bgra)
        .map_err(|e| format!("error: ocr_unavailable: cannot stage native OCR pixels: {e}"))?;
    let buffer = writer.DetachBuffer().map_err(|e| {
        format!("error: ocr_unavailable: cannot detach native OCR pixel buffer: {e}")
    })?;
    let bitmap =
        SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, img.w, img.h)
            .map_err(|e| format!("error: ocr_unavailable: cannot build native OCR bitmap: {e}"))?;
    let operation = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("error: ocr_unavailable: native OCR RecognizeAsync failed: {e}"))?;
    let result = operation
        .join()
        .map_err(|e| format!("error: ocr_unavailable: native OCR recognition failed: {e}"))?;
    let lines_view = result
        .Lines()
        .map_err(|e| format!("error: ocr_unavailable: cannot read native OCR lines: {e}"))?;
    let n = lines_view
        .Size()
        .map_err(|e| format!("error: ocr_unavailable: cannot size native OCR lines: {e}"))?;
    let line_total = n as usize;
    let mut lines = Vec::new();
    let mut word_truncated = false;
    for i in 0..n.min(MAX_OCR_LINES as u32) {
        let line = lines_view
            .GetAt(i)
            .map_err(|e| format!("error: ocr_unavailable: cannot read native OCR line {i}: {e}"))?;
        let text = line.Text().map(|h| h.to_string_lossy()).unwrap_or_default();
        let words_view = line.Words().map_err(|e| {
            format!("error: ocr_unavailable: cannot read native OCR words for line {i}: {e}")
        })?;
        let wn = words_view.Size().map_err(|e| {
            format!("error: ocr_unavailable: cannot size native OCR words for line {i}: {e}")
        })?;
        if wn as usize > MAX_OCR_WORDS_PER_LINE {
            word_truncated = true;
        }
        let mut words = Vec::new();
        for j in 0..wn.min(MAX_OCR_WORDS_PER_LINE as u32) {
            let word = words_view.GetAt(j).map_err(|e| {
                format!("error: ocr_unavailable: cannot read native OCR word {j} on line {i}: {e}")
            })?;
            let wt = word.Text().map(|h| h.to_string_lossy()).unwrap_or_default();
            let rect = word.BoundingRect().map_err(|e| {
                format!(
                    "error: ocr_unavailable: cannot read native OCR word rect {j} on line {i}: {e}"
                )
            })?;
            words.push(WordData {
                text: wt,
                rect: [
                    rect.X as f64,
                    rect.Y as f64,
                    rect.Width as f64,
                    rect.Height as f64,
                ],
            });
        }
        lines.push(LineData { text, words });
    }
    let text = result
        .Text()
        .map(|h| h.to_string_lossy())
        .unwrap_or_default();
    let text_angle = result.TextAngle().ok().and_then(|a| a.Value().ok());
    Ok(finalize_ocr_data(
        text,
        text_angle,
        line_total,
        lines,
        word_truncated,
    ))
}

fn validate_region_for_ocr(region: [i64; 4]) -> Result<(), String> {
    match crate::validate_region(region[0], region[1], region[2], region[3], MAX_GRAB_EDGE) {
        Ok(_) => Ok(()),
        Err(crate::RegionReject::Order) => {
            Err("error: bad_region: region must have right>left and bottom>top".to_string())
        }
        Err(crate::RegionReject::Extreme) => Err(
            "error: bad_region: region coordinates outside i32 range (would truncate on cast)"
                .to_string(),
        ),
        Err(crate::RegionReject::OverCap(rw, rh)) => Err(format!(
            "error: bad_region: region edges absurd (>8192, got {rw}x{rh})"
        )),
    }
}

fn lock_target(target: &Option<Value>, window: &Option<String>) -> Result<TargetLock, String> {
    let spec_v = match (target.as_ref(), window.as_ref()) {
        (Some(v), _) => Some(v.clone()),
        (None, Some(sel)) => Some(Value::String(sel.clone())),
        (None, None) => None,
    };
    let Some(v) = spec_v else {
        return Err("error: target_required: ocr needs a target or window selector".to_string());
    };
    let spec = TargetSpec::parse(&v).map_err(|e| e.text())?;
    crate::target::lock(&spec).map_err(|e| e.text())
}

struct WindowCrop {
    img: Img,
    crop: [i64; 4],
    kind: String,
    hwnd: i64,
    pid: u32,
    exe: String,
    title: String,
}

fn capture_window_crop(lock: &TargetLock, region: Option<[i64; 4]>) -> Result<WindowCrop, String> {
    lock.revalidate().map_err(|e| e.text())?;
    let hwnd = lock.hwnd as HWND;
    let cap = unsafe { capture_window(hwnd, false) }?;
    lock.revalidate().map_err(|e| e.text())?;
    let capture_rect = [
        cap.dwm[0] as i64,
        cap.dwm[1] as i64,
        cap.dwm[0] as i64 + cap.img.w as i64,
        cap.dwm[1] as i64 + cap.img.h as i64,
    ];
    let crop_rect = intersect_rect(capture_rect, region).ok_or_else(|| {
        "error: empty_crop: region rect is empty/outside the window capture".to_string()
    })?;
    let img = crop_img(&cap.img, capture_rect, crop_rect).ok_or_else(|| {
        "error: empty_crop: region rect is empty/outside the window capture".to_string()
    })?;
    let kind = if region.is_some() { "region" } else { "window" };
    Ok(WindowCrop {
        img,
        crop: crop_rect,
        kind: kind.to_string(),
        hwnd: cap.hwnd,
        pid: cap.pid,
        exe: cap.exe,
        title: cap.title,
    })
}

fn capture_region_only(region: [i64; 4]) -> Result<Img, String> {
    validate_region_for_ocr(region)?;
    let w = region[2] - region[0];
    let h = region[3] - region[1];
    bitblt_grab(region[0] as i32, region[1] as i32, w as i32, h as i32)
        .map_err(|e| format!("error: capture_failed: {e}"))
}

fn recognize_read(img: Img, language: Option<String>) -> Result<(OcrData, EngineInfo), String> {
    let token = crate::cancel::current_token();
    match recognize_wait(img, language, ocr_timeout_limit(), token, None)? {
        RecognitionOutcome::Done(data, info) => Ok((data, info)),
        RecognitionOutcome::Cancelled => Err(crate::deadline::cancelled_text("ocr read")),
        RecognitionOutcome::Stopped => Err("error: cancelled: ocr read stopped".to_string()),
    }
}

fn do_read(args: &OcrArgs, region: Option<[i64; 4]>) -> String {
    let (fg_before, cur_before) = hold_telemetry();
    let (img, source) = if args.target.is_some() || args.window.is_some() {
        let lock = match lock_target(&args.target, &args.window) {
            Ok(l) => l,
            Err(e) => return crate::err_result_text(&e),
        };
        match capture_window_crop(&lock, region) {
            Ok(c) => {
                let src = source_json(
                    &c.kind,
                    c.crop,
                    Some(c.hwnd),
                    Some(c.pid),
                    Some(&c.exe),
                    Some(&c.title),
                );
                (c.img, src)
            }
            Err(e) => return crate::err_result_text(&e),
        }
    } else if let Some(r) = region {
        match capture_region_only(r) {
            Ok(img) => {
                let src = source_json("region", r, None, None, None, None);
                (img, src)
            }
            Err(e) => return crate::err_result_text(&e),
        }
    } else {
        return crate::err_result_text(
            "error: target_required: ocr read needs target/window or an explicit region",
        );
    };
    let (fg_after, cur_after) = hold_telemetry();
    let img_w = img.w;
    let img_h = img.h;
    let hash = frame_hash(&img);
    let (data, info) = match recognize_read(img, args.language.clone()) {
        Ok(v) => v,
        Err(e) => return crate::err_result_text(&e),
    };
    let rec = Record {
        seq: 0,
        frame_hash: hash,
        width: img_w,
        height: img_h,
        captured_ms: now_ms(),
        data,
    };
    let mut out = record_json(&rec);
    out.remove("seq");
    out.insert("ok".to_string(), Value::from(true));
    out.insert("action".to_string(), Value::from("read"));
    out.insert("backend".to_string(), Value::from(OCR_BACKEND));
    out.insert("engine".to_string(), Value::Object(engine_json(&info)));
    out.insert("source".to_string(), Value::Object(source));
    out.insert(
        "foregroundUnchanged".to_string(),
        Value::from(fg_after == fg_before),
    );
    out.insert(
        "cursorUnchanged".to_string(),
        Value::from(cur_after == cur_before),
    );
    crate::wrapped_text(&crate::py_dumps(&Value::Object(out)))
}

fn watcher_summary(e: &WatcherEntry) -> Map<String, Value> {
    let live = e.shared.live.lock().unwrap_or_else(|p| p.into_inner());
    let mut m = Map::new();
    m.insert("id".to_string(), Value::from(e.id.clone()));
    m.insert("hwnd".to_string(), Value::from(e.hwnd));
    m.insert("pid".to_string(), Value::from(e.pid as i64));
    m.insert("exe".to_string(), Value::from(e.exe.clone()));
    m.insert("title".to_string(), Value::from(e.title.clone()));
    m.insert(
        "region".to_string(),
        match e.region {
            Some(r) => Value::from(r.iter().map(|v| Value::from(*v)).collect::<Vec<_>>()),
            None => Value::Null,
        },
    );
    m.insert(
        "language".to_string(),
        match &e.language {
            Some(l) => Value::from(l.clone()),
            None => Value::Null,
        },
    );
    m.insert("interval_ms".to_string(), Value::from(e.interval_ms));
    m.insert("ring_size".to_string(), Value::from(e.ring_size as i64));
    m.insert("status".to_string(), Value::from(live.status.clone()));
    m.insert("seq".to_string(), Value::from(live.seq));
    m.insert("ring_len".to_string(), Value::from(live.ring.len() as i64));
    m.insert("frames_seen".to_string(), Value::from(live.frames_seen));
    m.insert("ocr_runs".to_string(), Value::from(live.ocr_runs));
    m.insert(
        "skipped_frames".to_string(),
        Value::from(live.skipped_frames),
    );
    m.insert(
        "error".to_string(),
        match &live.error {
            Some(err) => Value::from(err.clone()),
            None => Value::Null,
        },
    );
    m
}

fn get_watcher(id: &str) -> Result<Arc<WatcherEntry>, String> {
    let map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
    map.get(id).cloned().ok_or_else(|| {
        format!(
            "error: bad_action: unknown ocr watcher id '{id}'; use action list to inspect armed watchers"
        )
    })
}

fn detail() -> Map<String, Value> {
    Map::new()
}

fn watcher_loop(lock: TargetLock, entry: Arc<WatcherEntry>) {
    let hwnd = entry.hwnd as HWND;
    let mut last_hash: Option<String> = None;
    loop {
        if entry.stop.load(Ordering::SeqCst) {
            break;
        }
        if let Err(e) = lock.revalidate() {
            fail_watcher(&entry, &e.text());
            break;
        }
        let cap = match unsafe { capture_window(hwnd, false) } {
            Ok(c) => c,
            Err(e) => {
                fail_watcher(&entry, &e);
                break;
            }
        };
        let capture_rect = [
            cap.dwm[0] as i64,
            cap.dwm[1] as i64,
            cap.dwm[0] as i64 + cap.img.w as i64,
            cap.dwm[1] as i64 + cap.img.h as i64,
        ];
        let crop_rect = match intersect_rect(capture_rect, entry.region) {
            Some(r) => r,
            None => {
                fail_watcher(
                    &entry,
                    "error: empty_crop: region rect is empty/outside the window capture",
                );
                break;
            }
        };
        let img = match crop_img(&cap.img, capture_rect, crop_rect) {
            Some(i) => i,
            None => {
                fail_watcher(
                    &entry,
                    "error: empty_crop: region rect is empty/outside the window capture",
                );
                break;
            }
        };
        let step = process_watcher_frame(&entry, img, &mut last_hash, |img| {
            recognize_wait(
                img,
                entry.language.clone(),
                ocr_timeout_limit(),
                None,
                Some(&entry.stop),
            )
        });
        match step {
            Ok(FrameStep::Continue) => {}
            Ok(FrameStep::Stop) => break,
            Err(e) => {
                if !entry.stop.load(Ordering::SeqCst) {
                    fail_watcher(&entry, &e);
                }
                break;
            }
        }
        if !sleep_until_interval(&entry) {
            break;
        }
    }
}

enum FrameStep {
    Continue,
    Stop,
}

fn process_watcher_frame<F>(
    entry: &WatcherEntry,
    img: Img,
    last_hash: &mut Option<String>,
    recognize: F,
) -> Result<FrameStep, String>
where
    F: FnOnce(Img) -> Result<RecognitionOutcome, String>,
{
    {
        let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
        live.frames_seen = live.frames_seen.saturating_add(1);
    }
    let hash = frame_hash(&img);
    if last_hash.as_deref() == Some(hash.as_str()) {
        let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
        live.skipped_frames = live.skipped_frames.saturating_add(1);
        return Ok(FrameStep::Continue);
    }
    let img_w = img.w;
    let img_h = img.h;
    match recognize(img)? {
        RecognitionOutcome::Stopped | RecognitionOutcome::Cancelled => Ok(FrameStep::Stop),
        RecognitionOutcome::Done(data, _info) => {
            if entry.stop.load(Ordering::SeqCst) {
                return Ok(FrameStep::Stop);
            }
            let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
            live.seq = live.seq.saturating_add(1);
            live.ocr_runs = live.ocr_runs.saturating_add(1);
            let rec = Record {
                seq: live.seq,
                frame_hash: hash.clone(),
                width: img_w,
                height: img_h,
                captured_ms: now_ms(),
                data,
            };
            push_record(&mut live.ring, entry.ring_size, rec);
            entry.shared.cv.notify_all();
            drop(live);
            *last_hash = Some(hash);
            Ok(FrameStep::Continue)
        }
    }
}

fn fail_watcher(entry: &WatcherEntry, error: &str) {
    let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
    if entry.stop.load(Ordering::SeqCst) {
        return;
    }
    if live.status == "running" {
        live.status = "error".to_string();
        live.error = Some(error.to_string());
    }
    entry.shared.cv.notify_all();
}

fn sleep_until_interval(entry: &WatcherEntry) -> bool {
    let deadline = Instant::now() + Duration::from_millis(entry.interval_ms);
    loop {
        if entry.stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline - now));
    }
}

fn validate_action_args(args: &OcrArgs) -> Result<(), String> {
    let action = args.action.trim();
    if !matches!(
        action,
        "read" | "watch" | "latest" | "wait_for" | "stop" | "list"
    ) {
        return Err(format!(
            "error: bad_action: ocr action must be one of read, watch, latest, wait_for, stop, list (got '{action}')"
        ));
    }
    if !(MIN_INTERVAL_MS as i64..=MAX_INTERVAL_MS as i64).contains(&args.interval_ms) {
        return Err(format!(
            "error: bad_action: interval_ms must be {MIN_INTERVAL_MS}..{MAX_INTERVAL_MS} (got {})",
            args.interval_ms
        ));
    }
    if !(1..=MAX_RING as i64).contains(&args.ring_size) {
        return Err(format!(
            "error: bad_action: ring_size must be 1..{MAX_RING} (got {})",
            args.ring_size
        ));
    }
    if !(0..=MAX_WAIT_MS as i64).contains(&args.timeout_ms) {
        return Err(format!(
            "error: bad_action: timeout_ms must be 0..{MAX_WAIT_MS} (got {})",
            args.timeout_ms
        ));
    }
    if args.since_seq.is_some_and(|s| s < 0) {
        return Err("error: bad_action: since_seq must be >= 0".to_string());
    }
    if let Some(lang) = &args.language {
        let t = lang.trim();
        if t.is_empty() {
            return Err(
                "error: ocr_language: language must be a non-empty BCP-47 tag; omit it to use the user profile languages"
                    .to_string(),
            );
        }
        if t.chars().count() > 64 {
            return Err("error: ocr_language: language tag is too long (max 64 chars)".to_string());
        }
    }
    if matches!(action, "read" | "watch") {
        if let Some(r) = args.region {
            validate_region_for_ocr(r)?;
        }
    }
    Ok(())
}

fn require_id(args: &OcrArgs, action: &str) -> Result<String, String> {
    let Some(id) = args.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(format!(
            "error: bad_action: ocr action '{action}' requires a non-empty id"
        ));
    };
    Ok(id.to_string())
}

pub fn dispatch_ocr(args: &OcrArgs) -> String {
    if let Err(e) = validate_action_args(args) {
        return crate::err_result_text(&e);
    }
    match args.action.trim() {
        "read" => do_read(args, args.region),
        "watch" => do_watch(args),
        "latest" => do_latest(args),
        "wait_for" => do_wait_for(args),
        "stop" => do_stop(args),
        "list" => do_list(),
        other => crate::err_result_text(&format!(
            "error: bad_action: ocr action must be one of read, watch, latest, wait_for, stop, list (got '{other}')"
        )),
    }
}

fn watcher_capacity_error() -> String {
    format!("error: bad_action: too many armed ocr watchers (max {MAX_WATCHERS}); stop one first")
}

fn do_watch(args: &OcrArgs) -> String {
    {
        let map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_WATCHERS {
            return crate::err_result_text(&watcher_capacity_error());
        }
    }
    if args.target.is_none() && args.window.is_none() {
        return crate::err_result_text(
            "error: target_required: ocr watch needs target or window (per-window watcher)",
        );
    }
    let lock = match lock_target(&args.target, &args.window) {
        Ok(l) => l,
        Err(e) => return crate::err_result_text(&e),
    };
    if let Err(e) = lock.revalidate() {
        return crate::err_result_text(&e.text());
    }
    let language = args
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if let Err(e) = probe_engine(language.clone()) {
        return crate::err_result_text(&e);
    }
    let seq_id = NEXT_WATCHER.fetch_add(1, Ordering::SeqCst) + 1;
    let id = format!("ocr-{seq_id}");
    let hwnd = lock.hwnd;
    let pid = lock.pid;
    let exe = lock.exe.clone();
    let title = unsafe { crate::win_text(hwnd as HWND) };
    let entry = Arc::new(WatcherEntry {
        id: id.clone(),
        seq_id,
        hwnd,
        pid,
        exe,
        title,
        region: args.region,
        language,
        interval_ms: args.interval_ms as u64,
        ring_size: args.ring_size as usize,
        stop: Arc::new(AtomicBool::new(false)),
        shared: Arc::new(WatcherShared {
            live: Mutex::new(WatcherLive::new()),
            cv: Condvar::new(),
        }),
    });
    {
        let mut map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= MAX_WATCHERS {
            return crate::err_result_text(&watcher_capacity_error());
        }
        map.insert(id.clone(), entry.clone());
    }
    let thread_entry = entry.clone();
    if let Err(e) = std::thread::Builder::new()
        .name(format!("puppet-ocr-{id}"))
        .spawn(move || watcher_loop(lock, thread_entry))
    {
        let mut map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(&id);
        return crate::err_result_text(&format!(
            "error: internal: cannot start ocr watcher thread: {e}"
        ));
    }
    let mut out = detail();
    out.insert("ok".to_string(), Value::from(true));
    out.insert("action".to_string(), Value::from("watch"));
    out.insert("backend".to_string(), Value::from(OCR_BACKEND));
    out.insert(
        "watcher".to_string(),
        Value::Object(watcher_summary(&entry)),
    );
    crate::wrapped_text(&crate::py_dumps(&Value::Object(out)))
}

fn do_latest(args: &OcrArgs) -> String {
    let id = match require_id(args, "latest") {
        Ok(i) => i,
        Err(e) => return crate::err_result_text(&e),
    };
    let entry = match get_watcher(&id) {
        Ok(e) => e,
        Err(e) => return crate::err_result_text(&e),
    };
    let summary = watcher_summary(&entry);
    let live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
    let result = live.ring.back().map(|r| Value::Object(record_json(r)));
    let available = result.is_some();
    drop(live);
    let mut out = detail();
    out.insert("ok".to_string(), Value::from(true));
    out.insert("action".to_string(), Value::from("latest"));
    out.insert("backend".to_string(), Value::from(OCR_BACKEND));
    out.insert("watcher".to_string(), Value::Object(summary));
    out.insert("available".to_string(), Value::from(available));
    out.insert("result".to_string(), result.unwrap_or(Value::Null));
    crate::wrapped_text(&crate::py_dumps(&Value::Object(out)))
}

fn do_wait_for(args: &OcrArgs) -> String {
    let id = match require_id(args, "wait_for") {
        Ok(i) => i,
        Err(e) => return crate::err_result_text(&e),
    };
    let entry = match get_watcher(&id) {
        Ok(e) => e,
        Err(e) => return crate::err_result_text(&e),
    };
    let token = crate::cancel::current_token();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(args.timeout_ms as u64);
    let baseline = match args.since_seq {
        Some(s) => s as u64,
        None => {
            let live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
            live.seq
        }
    };
    let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        if let Some(rec) = live.ring.iter().rev().find(|r| r.seq > baseline) {
            let recv = Value::Object(record_json(rec));
            let waited = started.elapsed().as_secs_f64() * 1000.0;
            drop(live);
            let summary = watcher_summary(&entry);
            let mut out = detail();
            out.insert("ok".to_string(), Value::from(true));
            out.insert("action".to_string(), Value::from("wait_for"));
            out.insert("backend".to_string(), Value::from(OCR_BACKEND));
            out.insert("watcher".to_string(), Value::Object(summary));
            out.insert("result".to_string(), recv);
            out.insert("available".to_string(), Value::from(true));
            out.insert("waited_ms".to_string(), Value::from(waited));
            return crate::wrapped_text(&crate::py_dumps(&Value::Object(out)));
        }
        if token.as_ref().is_some_and(|t| t.load(Ordering::SeqCst)) {
            return crate::err_result_text(&crate::deadline::cancelled_text("ocr wait_for"));
        }
        if live.status == "error" {
            let err = live.error.clone().unwrap_or_else(|| {
                "error: ocr_unavailable: ocr watcher stopped with an error".to_string()
            });
            return crate::err_result_text(&err);
        }
        if live.status == "stopped" {
            return crate::err_result_text(&format!(
                "error: bad_action: ocr watcher '{id}' was stopped before a new result arrived; arm a new watch to resume"
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return crate::err_result_text(&format!(
                "error: ocr_timeout: wait_for on watcher '{id}' saw no new result within {}ms; call latest or list to inspect the watcher",
                args.timeout_ms
            ));
        }
        let slice = Duration::from_millis(20).min(deadline - now);
        let (guard, _) = entry
            .shared
            .cv
            .wait_timeout(live, slice)
            .unwrap_or_else(|p| p.into_inner());
        live = guard;
    }
}

fn do_stop(args: &OcrArgs) -> String {
    let id = match require_id(args, "stop") {
        Ok(i) => i,
        Err(e) => return crate::err_result_text(&e),
    };
    let entry = {
        let mut map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(&id)
    };
    let Some(entry) = entry else {
        return crate::err_result_text(&format!(
            "error: bad_action: unknown ocr watcher id '{id}'; use action list to inspect armed watchers"
        ));
    };
    entry.stop.store(true, Ordering::SeqCst);
    {
        let mut live = entry.shared.live.lock().unwrap_or_else(|p| p.into_inner());
        live.status = "stopped".to_string();
        entry.shared.cv.notify_all();
    }
    let mut out = detail();
    out.insert("ok".to_string(), Value::from(true));
    out.insert("action".to_string(), Value::from("stop"));
    out.insert("backend".to_string(), Value::from(OCR_BACKEND));
    out.insert("stopped".to_string(), Value::from(true));
    out.insert(
        "watcher".to_string(),
        Value::Object(watcher_summary(&entry)),
    );
    crate::wrapped_text(&crate::py_dumps(&Value::Object(out)))
}

fn do_list() -> String {
    let entries: Vec<Arc<WatcherEntry>> = {
        let map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
        let mut v: Vec<Arc<WatcherEntry>> = map.values().cloned().collect();
        v.sort_by_key(|e| e.seq_id);
        v
    };
    let watchers: Vec<Value> = entries
        .iter()
        .map(|e| Value::Object(watcher_summary(e)))
        .collect();
    let count = watchers.len() as i64;
    let mut out = detail();
    out.insert("ok".to_string(), Value::from(true));
    out.insert("action".to_string(), Value::from("list"));
    out.insert("backend".to_string(), Value::from(OCR_BACKEND));
    out.insert("watchers".to_string(), Value::Array(watchers));
    out.insert("count".to_string(), Value::from(count));
    crate::wrapped_text(&crate::py_dumps(&Value::Object(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    static WATCHER_TEST_LOCK: Mutex<()> = Mutex::new(());
    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn watcher_test_guard() -> std::sync::MutexGuard<'static, ()> {
        WATCHER_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn env_test_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn img(w: i32, h: i32, px: Vec<u8>) -> Img {
        Img { w, h, px }
    }

    fn fake_entry(id: &str, seq_id: u64, ring_size: usize) -> Arc<WatcherEntry> {
        Arc::new(WatcherEntry {
            id: id.to_string(),
            seq_id,
            hwnd: 0,
            pid: 0,
            exe: "x.exe".to_string(),
            title: "t".to_string(),
            region: None,
            language: None,
            interval_ms: 1000,
            ring_size,
            stop: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(WatcherShared {
                live: Mutex::new(WatcherLive::new()),
                cv: Condvar::new(),
            }),
        })
    }

    fn install_watcher(entry: &Arc<WatcherEntry>) {
        WATCHERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(entry.id.clone(), entry.clone());
    }

    fn remove_watcher(id: &str) {
        WATCHERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id);
    }

    fn parse_error(out: &str) -> String {
        let v: Value = serde_json::from_str(out).expect("dispatch payload is JSON");
        assert_eq!(v["isError"], Value::from(true), "{out}");
        v["structuredContent"]["error"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn frame_hash_is_stable_and_changes_with_pixels() {
        let a = img(2, 1, vec![1, 2, 3, 4, 5, 6]);
        let b = img(2, 1, vec![1, 2, 3, 4, 5, 6]);
        let c = img(2, 1, vec![1, 2, 3, 4, 5, 7]);
        assert_eq!(frame_hash(&a), frame_hash(&b));
        assert_ne!(frame_hash(&a), frame_hash(&c));
        assert_eq!(frame_hash(&a).len(), 16);
    }

    #[test]
    fn crop_geometry_intersects_and_extracts_pixels() {
        let base = img(4, 2, (0..24).map(|i| i as u8).collect());
        let capture = [100, 200, 104, 202];
        let crop = intersect_rect(capture, Some([101, 200, 103, 202])).unwrap();
        assert_eq!(crop, [101, 200, 103, 202]);
        let out = crop_img(&base, capture, crop).unwrap();
        assert_eq!((out.w, out.h), (2, 2));
        assert_eq!(&out.px[..3], &[3, 4, 5]);
        assert_eq!(&out.px[3..6], &[6, 7, 8]);
        assert!(intersect_rect(capture, Some([0, 0, 10, 10])).is_none());
        assert!(crop_img(&base, capture, [99, 200, 103, 202]).is_none());
        assert_eq!(intersect_rect(capture, None), Some(capture));
    }

    #[test]
    fn rgb_to_bgra_swaps_channels_and_sets_opaque_alpha() {
        let out = rgb_to_bgra(&img(2, 1, vec![10, 20, 30, 40, 50, 60]));
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn fit_to_max_dimension_preserves_aspect_and_skips_small() {
        let small = img(10, 5, vec![128; 10 * 5 * 3]);
        assert!(fit_to_max_dimension(&small, 20).is_none());
        let big = img(100, 50, vec![128; 100 * 50 * 3]);
        let fit = fit_to_max_dimension(&big, 20).unwrap();
        assert_eq!((fit.w, fit.h), (20, 10));
    }

    #[test]
    fn ring_is_bounded_and_keeps_newest_in_order() {
        let mut ring = VecDeque::new();
        for seq in 1..=5u64 {
            push_record(
                &mut ring,
                3,
                Record {
                    seq,
                    frame_hash: format!("{seq:x}"),
                    width: 1,
                    height: 1,
                    captured_ms: seq,
                    data: OcrData {
                        text: format!("t{seq}"),
                        lines: vec![],
                        text_angle: None,
                        truncated: false,
                    },
                },
            );
        }
        assert_eq!(ring.len(), 3);
        let seqs: Vec<u64> = ring.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
    }

    #[test]
    fn normalize_data_caps_text_lines_and_words() {
        let long = "x".repeat(MAX_OCR_TEXT_CHARS + 10);
        let lines = vec![
            LineData {
                text: "line".to_string(),
                words: vec![
                    WordData {
                        text: "w".to_string(),
                        rect: [0.0, 0.0, 1.0, 1.0],
                    };
                    MAX_OCR_WORDS_PER_LINE + 3
                ],
            };
            MAX_OCR_LINES + 2
        ];
        let out = normalize_data(OcrData {
            text: long,
            lines,
            text_angle: Some(0.0),
            truncated: false,
        });
        assert!(out.truncated);
        assert_eq!(out.text.chars().count(), MAX_OCR_TEXT_CHARS);
        assert_eq!(out.lines.len(), MAX_OCR_LINES);
        assert_eq!(out.lines[0].words.len(), MAX_OCR_WORDS_PER_LINE);
        let keeps = normalize_data(OcrData {
            text: "short".to_string(),
            lines: vec![],
            text_angle: None,
            truncated: true,
        });
        assert!(
            keeps.truncated,
            "normalize must preserve an earlier cap flag"
        );
    }

    #[test]
    fn production_finalize_marks_dropped_lines_and_words_as_truncated() {
        let capped_lines = vec![
            LineData {
                text: "kept".to_string(),
                words: vec![],
            };
            MAX_OCR_LINES
        ];
        let dropped_lines = finalize_ocr_data(
            "kept".to_string(),
            None,
            MAX_OCR_LINES + 3,
            capped_lines,
            false,
        );
        assert!(dropped_lines.truncated);
        assert_eq!(dropped_lines.lines.len(), MAX_OCR_LINES);
        let dropped_words = finalize_ocr_data(
            "kept".to_string(),
            None,
            1,
            vec![LineData {
                text: "kept".to_string(),
                words: vec![WordData {
                    text: "w".to_string(),
                    rect: [0.0, 0.0, 1.0, 1.0],
                }],
            }],
            true,
        );
        assert!(dropped_words.truncated);
        let plain = finalize_ocr_data(
            "kept".to_string(),
            Some(0.0),
            1,
            vec![LineData {
                text: "kept".to_string(),
                words: vec![],
            }],
            false,
        );
        assert!(!plain.truncated);
    }

    #[test]
    fn watcher_loop_step_skips_ocr_on_identical_frame_hash() {
        let entry = fake_entry("ocr-skip", 1, 4);
        let mut last_hash = None;
        let mut calls = 0usize;
        let fake_recognize = |calls: &mut usize| {
            *calls += 1;
            Ok(RecognitionOutcome::Done(
                OcrData {
                    text: "frame".to_string(),
                    lines: vec![],
                    text_angle: None,
                    truncated: false,
                },
                EngineInfo {
                    language: "test".to_string(),
                    languages: vec!["test".to_string()],
                    max_image_dimension: 0,
                    fallback: false,
                },
            ))
        };
        let step = process_watcher_frame(
            &entry,
            img(2, 1, vec![1, 2, 3, 4, 5, 6]),
            &mut last_hash,
            |_i| fake_recognize(&mut calls),
        )
        .expect("first frame");
        assert!(matches!(step, FrameStep::Continue));
        assert_eq!(calls, 1);
        let step = process_watcher_frame(
            &entry,
            img(2, 1, vec![1, 2, 3, 4, 5, 6]),
            &mut last_hash,
            |_i| fake_recognize(&mut calls),
        )
        .expect("skipped frame");
        assert!(matches!(step, FrameStep::Continue));
        assert_eq!(calls, 1, "identical frame hash must skip OCR");
        {
            let live = entry.shared.live.lock().unwrap();
            assert_eq!(live.frames_seen, 2);
            assert_eq!(live.skipped_frames, 1);
            assert_eq!(live.ocr_runs, 1);
            assert_eq!(live.seq, 1);
            assert_eq!(live.ring.len(), 1);
        }
        let step = process_watcher_frame(
            &entry,
            img(2, 1, vec![1, 2, 3, 4, 5, 7]),
            &mut last_hash,
            |_i| fake_recognize(&mut calls),
        )
        .expect("changed frame");
        assert!(matches!(step, FrameStep::Continue));
        assert_eq!(calls, 2);
        let live = entry.shared.live.lock().unwrap();
        assert_eq!(live.frames_seen, 3);
        assert_eq!(live.skipped_frames, 1);
        assert_eq!(live.ocr_runs, 2);
        assert_eq!(live.seq, 2);
        assert_eq!(live.ring.len(), 2);
    }

    #[test]
    fn action_validation_names_typed_errors_for_typos_and_ranges() {
        let base = || OcrArgs {
            action: "list".to_string(),
            target: None,
            window: None,
            region: None,
            language: None,
            id: None,
            interval_ms: 1000,
            ring_size: 8,
            timeout_ms: 5000,
            since_seq: None,
        };
        let mut a = base();
        a.action = "reed".to_string();
        let err = validate_action_args(&a).unwrap_err();
        assert!(err.starts_with("error: bad_action:"), "{err}");
        let mut a = base();
        a.interval_ms = 10;
        assert!(validate_action_args(&a)
            .unwrap_err()
            .contains("interval_ms"));
        let mut a = base();
        a.ring_size = 0;
        assert!(validate_action_args(&a).unwrap_err().contains("ring_size"));
        let mut a = base();
        a.timeout_ms = -1;
        assert!(validate_action_args(&a).unwrap_err().contains("timeout_ms"));
        let mut a = base();
        a.since_seq = Some(-2);
        assert!(validate_action_args(&a).unwrap_err().contains("since_seq"));
        let mut a = base();
        a.language = Some("  ".to_string());
        let err = validate_action_args(&a).unwrap_err();
        assert!(err.starts_with("error: ocr_language:"), "{err}");
        let mut a = base();
        a.action = "read".to_string();
        a.region = Some([10, 10, 5, 20]);
        let err = validate_action_args(&a).unwrap_err();
        assert!(err.starts_with("error: bad_region:"), "{err}");
    }

    fn base_args(action: &str) -> OcrArgs {
        OcrArgs {
            action: action.to_string(),
            target: None,
            window: None,
            region: None,
            language: None,
            id: None,
            interval_ms: 1000,
            ring_size: 8,
            timeout_ms: 5000,
            since_seq: None,
        }
    }

    #[test]
    fn missing_ids_and_unknown_actions_are_typed() {
        let _g = watcher_test_guard();
        let args = base_args("latest");
        let err = require_id(&args, "latest").unwrap_err();
        assert!(err.starts_with("error: bad_action:"), "{err}");
        let out = dispatch_ocr(&base_args("watch"));
        let v: Value = serde_json::from_str(&out).unwrap();
        let text = v["structuredContent"]["error"].as_str().unwrap();
        assert!(text.contains("target_required"), "{text}");
        let out = dispatch_ocr(&base_args("list"));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["isError"], Value::from(false));
        assert_eq!(v["structuredContent"]["action"], Value::from("list"));
        let out = dispatch_ocr(&base_args("reed"));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["isError"], Value::from(true));
        assert!(v["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("bad_action"));
    }

    #[test]
    fn watcher_summary_and_latest_roundtrip_shape() {
        let entry = fake_entry("ocr-test", 0, 2);
        {
            let mut live = entry.shared.live.lock().unwrap();
            push_record(
                &mut live.ring,
                2,
                Record {
                    seq: 1,
                    frame_hash: "abc".to_string(),
                    width: 1,
                    height: 1,
                    captured_ms: 1,
                    data: OcrData {
                        text: "hello".to_string(),
                        lines: vec![],
                        text_angle: None,
                        truncated: false,
                    },
                },
            );
            live.seq = 1;
        }
        let s = watcher_summary(&entry);
        assert_eq!(s["id"], Value::from("ocr-test"));
        assert_eq!(s["seq"], Value::from(1));
        assert_eq!(s["ring_len"], Value::from(1));
        let rec = record_json(entry.shared.live.lock().unwrap().ring.back().unwrap());
        assert_eq!(rec["text"], Value::from("hello"));
        assert_eq!(rec["seq"], Value::from(1));
    }

    #[test]
    fn ocr_timeout_env_is_read_clamped_and_mapped_to_error() {
        assert_eq!(
            parse_ocr_timeout(None),
            Duration::from_millis(OCR_TIMEOUT_DEFAULT_MS)
        );
        assert_eq!(
            parse_ocr_timeout(Some("not-a-number")),
            Duration::from_millis(OCR_TIMEOUT_DEFAULT_MS)
        );
        assert_eq!(parse_ocr_timeout(Some("")), Duration::from_millis(15000));
        assert_eq!(parse_ocr_timeout(Some(" 250 ")), Duration::from_millis(250));
        assert_eq!(
            parse_ocr_timeout(Some("0")),
            Duration::from_millis(OCR_TIMEOUT_MIN_MS)
        );
        assert_eq!(
            parse_ocr_timeout(Some("999999999")),
            Duration::from_millis(OCR_TIMEOUT_MAX_MS)
        );
        let _g = env_test_guard();
        let prior = std::env::var("PUPPET_OCR_TIMEOUT_MS").ok();
        std::env::set_var("PUPPET_OCR_TIMEOUT_MS", "250");
        assert_eq!(ocr_timeout_limit(), Duration::from_millis(250));
        std::env::set_var("PUPPET_OCR_TIMEOUT_MS", "999999999");
        assert_eq!(
            ocr_timeout_limit(),
            Duration::from_millis(OCR_TIMEOUT_MAX_MS)
        );
        std::env::set_var("PUPPET_OCR_TIMEOUT_MS", "junk");
        assert_eq!(
            ocr_timeout_limit(),
            Duration::from_millis(OCR_TIMEOUT_DEFAULT_MS)
        );
        match prior {
            Some(v) => std::env::set_var("PUPPET_OCR_TIMEOUT_MS", v),
            None => std::env::remove_var("PUPPET_OCR_TIMEOUT_MS"),
        }
        let msg = recognition_timeout_error(Duration::from_millis(250));
        assert!(msg.starts_with("error: ocr_timeout:"), "{msg}");
        assert!(msg.contains("250ms"), "{msg}");
    }

    #[test]
    fn wait_for_times_out_with_typed_ocr_timeout() {
        let _g = watcher_test_guard();
        let id = "ocr-test-timeout";
        let entry = fake_entry(id, 1, 2);
        install_watcher(&entry);
        let mut wait = base_args("wait_for");
        wait.id = Some(id.to_string());
        wait.timeout_ms = 120;
        let started = Instant::now();
        let out = dispatch_ocr(&wait);
        let elapsed = started.elapsed();
        remove_watcher(id);
        let err = parse_error(&out);
        assert!(elapsed >= Duration::from_millis(90), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
        assert!(err.starts_with("error: ocr_timeout:"), "{err}");
        assert!(err.contains("wait_for"), "{err}");
    }

    #[test]
    fn wait_for_wakes_promptly_when_watcher_is_stopped() {
        let _g = watcher_test_guard();
        let id = "ocr-test-stop";
        let entry = fake_entry(id, 2, 2);
        install_watcher(&entry);
        let mut wait = base_args("wait_for");
        wait.id = Some(id.to_string());
        wait.timeout_ms = 3000;
        let started = Instant::now();
        let handle = std::thread::spawn(move || dispatch_ocr(&wait));
        std::thread::sleep(Duration::from_millis(150));
        let mut stop = base_args("stop");
        stop.id = Some(id.to_string());
        let stop_out = dispatch_ocr(&stop);
        let stop_v: Value = serde_json::from_str(&stop_out).unwrap();
        assert_eq!(stop_v["isError"], Value::from(false), "{stop_out}");
        assert_eq!(
            stop_v["structuredContent"]["watcher"]["status"],
            Value::from("stopped")
        );
        let stopped_at = Instant::now();
        let out = handle.join().expect("wait_for thread");
        let after_stop = stopped_at.elapsed();
        assert!(
            after_stop < Duration::from_millis(1000),
            "wait_for took {after_stop:?} after stop"
        );
        assert!(
            started.elapsed() < Duration::from_millis(2000),
            "wait_for did not wake before its 3000ms deadline: {:?}",
            started.elapsed()
        );
        let err = parse_error(&out);
        assert!(err.starts_with("error: bad_action:"), "{err}");
        assert!(err.contains("stopped"), "{err}");
    }

    #[test]
    fn wait_for_honours_cancellation_token_promptly() {
        let _g = watcher_test_guard();
        let id = "ocr-test-cancel";
        let entry = fake_entry(id, 3, 2);
        install_watcher(&entry);
        let token = Arc::new(AtomicBool::new(false));
        let thread_token = token.clone();
        let mut wait = base_args("wait_for");
        wait.id = Some(id.to_string());
        wait.timeout_ms = 3000;
        let handle = std::thread::spawn(move || {
            crate::cancel::set_current(thread_token);
            let out = dispatch_ocr(&wait);
            crate::cancel::clear_current();
            out
        });
        std::thread::sleep(Duration::from_millis(150));
        let cancelled_at = Instant::now();
        token.store(true, Ordering::SeqCst);
        let out = handle.join().expect("wait_for cancellation thread");
        let after_cancel = cancelled_at.elapsed();
        remove_watcher(id);
        assert!(
            after_cancel < Duration::from_millis(1000),
            "wait_for cancellation took {after_cancel:?}"
        );
        let err = parse_error(&out);
        assert!(err.starts_with("error: cancelled:"), "{err}");
    }

    #[test]
    fn watcher_registry_caps_at_sixteen_blockingly() {
        let _g = watcher_test_guard();
        {
            let mut map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
            map.clear();
            for i in 0..MAX_WATCHERS {
                let id = format!("ocr-cap-{i}");
                map.insert(id.clone(), fake_entry(&id, i as u64, 2));
            }
        }
        let out = dispatch_ocr(&base_args("watch"));
        {
            let mut map = WATCHERS.lock().unwrap_or_else(|p| p.into_inner());
            map.clear();
        }
        let err = parse_error(&out);
        assert!(err.starts_with("error: bad_action:"), "{err}");
        assert!(err.contains("too many armed ocr watchers"), "{err}");
        assert!(err.contains(&MAX_WATCHERS.to_string()), "{err}");
    }
}
