use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

pub(crate) const UIA_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LIVE_HELPERS: usize = 16;
static LIVE_HELPERS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(|| Arc::new(AtomicUsize::new(0)));

struct HelperTracker(Arc<AtomicUsize>);

impl Drop for HelperTracker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Family {
    Uia,
    Capture,
}

impl Family {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Family::Uia => "uia_timeout",
            Family::Capture => "capture_timeout",
        }
    }

    fn default_limit(self) -> Duration {
        match self {
            Family::Uia => UIA_TIMEOUT,
            Family::Capture => CAPTURE_TIMEOUT,
        }
    }

    fn limit_var(self) -> &'static str {
        match self {
            Family::Uia => "PUPPET_UIA_TIMEOUT_MS",
            Family::Capture => "PUPPET_CAPTURE_TIMEOUT_MS",
        }
    }

    fn stall_var(self) -> &'static str {
        match self {
            Family::Uia => "PUPPET_TEST_STALL_UIA_MS",
            Family::Capture => "PUPPET_TEST_STALL_CAPTURE_MS",
        }
    }

    fn stall_armed(self) -> &'static AtomicBool {
        static UIA: AtomicBool = AtomicBool::new(true);
        static CAPTURE: AtomicBool = AtomicBool::new(true);
        match self {
            Family::Uia => &UIA,
            Family::Capture => &CAPTURE,
        }
    }
}

pub(crate) fn timeout_text(f: Family, op: &str, limit: Duration) -> String {
    format!(
        "error: {}: {} did not return within {}ms: the target's UI thread is not \
         responding; retry, or capture the desktop instead. The abandoned call may \
         still complete, so its effect is unverified.",
        f.code(),
        op,
        limit.as_millis()
    )
}

fn parse_limit(raw: Option<&str>, default: Duration) -> Duration {
    match raw.map(str::trim).and_then(|s| s.parse::<u64>().ok()) {
        Some(ms) => Duration::from_millis(ms).clamp(MIN_TIMEOUT, MAX_TIMEOUT),
        None => default,
    }
}

pub(crate) fn limit(f: Family) -> Duration {
    let raw = std::env::var(f.limit_var()).ok();
    parse_limit(raw.as_deref(), f.default_limit())
}

fn stall_for(f: Family) -> Option<u64> {
    let ms = std::env::var(f.stall_var())
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    if f.stall_armed().swap(false, Ordering::SeqCst) {
        Some(ms)
    } else {
        None
    }
}

pub(crate) fn bound<T, F>(f: Family, op: &str, work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    bound_with(f, op, limit(f), stall_for(f), work)
}

pub(crate) fn cancelled_text(op: &str) -> String {
    format!(
        "error: cancelled: {op} cancelled before it completed; delivered unknown, effect unverified"
    )
}

fn bound_with<T, F>(
    f: Family,
    op: &str,
    limit: Duration,
    stall: Option<u64>,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    bound_with_capped(
        f,
        op,
        limit,
        stall,
        LIVE_HELPERS.clone(),
        MAX_LIVE_HELPERS,
        work,
    )
}

fn bound_with_capped<T, F>(
    f: Family,
    op: &str,
    limit: Duration,
    stall: Option<u64>,
    live: Arc<AtomicUsize>,
    cap: usize,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if live.fetch_add(1, Ordering::SeqCst) >= cap {
        live.fetch_sub(1, Ordering::SeqCst);
        return Err(format!(
            "error: internal: could not start the {op} helper thread: too many live helper threads ({cap} cap); the target may be wedged, retry shortly"
        ));
    }
    let tracker = HelperTracker(live);
    let token = crate::cancel::current_token();
    let (tx, rx) = mpsc::channel::<T>();
    let helper_token = token.clone();
    let handle = match std::thread::Builder::new()
        .name(format!("puppet-{op}"))
        .spawn(move || {
            let _tracker = tracker;
            if let Some(t) = helper_token {
                crate::cancel::set_current(t);
            }
            crate::uia::ensure_com();
            if let Some(ms) = stall {
                std::thread::sleep(Duration::from_millis(ms));
            }
            let _ = tx.send(work());
            crate::cancel::clear_current();
        }) {
        Ok(h) => h,
        Err(e) => {
            return Err(format!(
                "error: internal: could not start the {op} helper thread: {e}"
            ))
        }
    };
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(t) = token.as_ref() {
            if t.load(Ordering::SeqCst) {
                drop(handle);
                return Err(cancelled_text(op));
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            drop(handle);
            return Err(timeout_text(f, op, limit));
        }
        let slice = Duration::from_millis(10).min(deadline - now);
        match rx.recv_timeout(slice) {
            Ok(v) => {
                let _ = handle.join();
                return Ok(v);
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                return Err(format!(
                    "error: internal: the {op} helper thread ended without a result"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_the_documented_vocabulary() {
        assert_eq!(Family::Uia.code(), "uia_timeout");
        assert_eq!(Family::Capture.code(), "capture_timeout");
    }

    #[test]
    fn deadline_defaults_when_unset_or_garbage() {
        assert_eq!(parse_limit(None, UIA_TIMEOUT), UIA_TIMEOUT);
        assert_eq!(parse_limit(None, CAPTURE_TIMEOUT), CAPTURE_TIMEOUT);
        assert_eq!(parse_limit(Some("not-a-number"), UIA_TIMEOUT), UIA_TIMEOUT);
        assert_eq!(parse_limit(Some(""), UIA_TIMEOUT), UIA_TIMEOUT);
    }

    #[test]
    fn deadline_override_is_clamped_not_unbounded() {
        assert_eq!(
            parse_limit(Some("250"), UIA_TIMEOUT),
            Duration::from_millis(250)
        );
        assert_eq!(
            parse_limit(Some(" 250 "), UIA_TIMEOUT),
            Duration::from_millis(250)
        );
        assert_eq!(parse_limit(Some("0"), UIA_TIMEOUT), MIN_TIMEOUT);
        assert_eq!(parse_limit(Some("999999999"), CAPTURE_TIMEOUT), MAX_TIMEOUT);
    }

    #[tear_pbt::test]
    fn parse_limit_always_clamps_to_timeout_band() {
        use tear_pbt::prelude::*;
        let input = gens::tuple((gens::u64_range(0..=200_000), gens::bool()));
        property(input, |cx, (ms, padded)| {
            cx.collect(if padded { "padded" } else { "plain" });
            let raw = if padded {
                format!(" {ms} ")
            } else {
                ms.to_string()
            };
            let got = parse_limit(Some(&raw), UIA_TIMEOUT);
            prop_assert!(
                got >= MIN_TIMEOUT && got <= MAX_TIMEOUT,
                "clamp_bound: parse_limit({raw:?}) = {got:?} outside 50ms..=120s"
            );
            let want = Duration::from_millis(ms.clamp(50, 120_000));
            prop_assert_eq!(got, want, "clamp_value");
        })
        .check();
    }

    #[test]
    fn timeout_text_names_code_deadline_cause_and_recovery() {
        let t = timeout_text(Family::Capture, "capture_window", Duration::from_secs(10));
        assert!(
            t.starts_with("error: capture_timeout: capture_window did not return within 10000ms"),
            "{t}"
        );
        assert!(
            t.contains("the target's UI thread is not responding"),
            "{t}"
        );
        assert!(t.contains("retry, or capture the desktop instead"), "{t}");
        assert!(t.contains("unverified"), "{t}");
    }

    #[test]
    fn bound_returns_the_typed_line_when_the_work_overruns() {
        let started = std::time::Instant::now();
        let err = bound_with(
            Family::Uia,
            "uia_activate",
            Duration::from_millis(150),
            None,
            || {
                std::thread::sleep(Duration::from_secs(2));
                7u8
            },
        )
        .expect_err("an overrunning helper must not yield a value");
        assert!(err.starts_with("error: uia_timeout: uia_activate"), "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "the deadline must fire, not the sleep: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bound_returns_the_value_when_the_work_finishes() {
        let got = bound_with(
            Family::Capture,
            "capture_window",
            Duration::from_secs(5),
            None,
            || 41u8 + 1,
        )
        .expect("work under the deadline returns its value");
        assert_eq!(got, 42);
    }

    #[test]
    fn bound_returns_cancelled_promptly_when_the_token_flips() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let token = Arc::new(AtomicBool::new(false));
        crate::cancel::set_current(token.clone());
        let flip = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            flip.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let err = bound_with(
            Family::Uia,
            "uia_activate",
            Duration::from_secs(5),
            Some(2000),
            || {
                assert!(
                    crate::cancel::cancelled(),
                    "the helper thread must share the real cancel token"
                );
                7u8
            },
        )
        .expect_err("a cancelled helper must not yield a value");
        crate::cancel::clear_current();
        assert!(err.starts_with("error: cancelled: uia_activate"), "{err}");
        assert!(err.contains("delivered unknown"), "{err}");
        assert!(err.contains("effect unverified"), "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "cancel must return promptly, not after the stall: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bound_reports_a_helper_that_dies_without_a_result() {
        let err = bound_with(
            Family::Uia,
            "uia_element_list",
            Duration::from_secs(5),
            None,
            || panic!("helper dies"),
        )
        .expect_err("a dead helper cannot produce a result");
        assert!(
            err.starts_with(
                "error: internal: the uia_element_list helper thread ended without a result"
            ),
            "{err}"
        );
    }

    #[test]
    fn abandoned_helpers_are_capped_and_reaped() {
        let live = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let err = bound_with_capped(
                Family::Uia,
                "uia_activate",
                Duration::from_millis(100),
                None,
                live.clone(),
                2,
                || {
                    std::thread::sleep(Duration::from_secs(2));
                    7u8
                },
            )
            .expect_err("a stalled helper must time out");
            assert!(err.starts_with("error: uia_timeout: uia_activate"), "{err}");
        }
        assert_eq!(
            live.load(Ordering::SeqCst),
            2,
            "both stalled helpers must stay counted live"
        );
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        let started = std::time::Instant::now();
        let err = bound_with_capped(
            Family::Uia,
            "uia_activate",
            Duration::from_secs(5),
            None,
            live.clone(),
            2,
            move || {
                ran2.store(true, Ordering::SeqCst);
                9u8
            },
        )
        .expect_err("a call past the live-helper cap must fail without spawning");
        assert!(err.contains("too many live helper threads"), "{err}");
        assert!(!ran.load(Ordering::SeqCst), "rejected work must never run");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cap rejection must be immediate: {:?}",
            started.elapsed()
        );
        assert_eq!(
            live.load(Ordering::SeqCst),
            2,
            "rejection must not consume a slot"
        );
        let t0 = std::time::Instant::now();
        while live.load(Ordering::SeqCst) > 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "abandoned helpers must be reaped when their work returns"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
