use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(60);

fn live() -> bool {
    if std::env::var("PUPPET_LIVE_DESKTOP").as_deref() == Ok("1") {
        true
    } else {
        println!("SKIP p4a_monitor: set PUPPET_LIVE_DESKTOP=1 to run (needs an interactive Windows session)");
        false
    }
}

struct Session {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: Receiver<String>,
}

impl Session {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_puppet"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn puppet binary");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let t = line.trim().to_string();
                        if t.is_empty() {
                            continue;
                        }
                        if tx.send(t).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Session { child, stdin, rx }
    }

    fn result(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        });
        let line = serde_json::to_string(&frame).unwrap();
        self.stdin.write_all(line.as_bytes()).expect("write frame");
        self.stdin.write_all(b"\n").expect("write newline");
        self.stdin.flush().expect("flush frame");
        let resp: Value = self
            .rx
            .recv_timeout(TIMEOUT)
            .ok()
            .map(|l| serde_json::from_str(&l).expect("response is JSON"))
            .expect("response in time");
        resp.get("result")
            .cloned()
            .unwrap_or_else(|| panic!("tools/call {name} must succeed, got: {resp}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn shot_of(r: &Value, what: &str) -> Value {
    r.get("structuredContent")
        .cloned()
        .unwrap_or_else(|| panic!("{what} must carry structuredContent, got: {r}"))
}

/// Assert the capture contract that matters on any runner: a non-empty shot
/// with a backend the product can name. DXGI is a fast path that needs an
/// interactive Windows session; without one the product deliberately falls
/// back to GDI and reports `gdi`. A particular vendor value is a property
/// of the runner, not of the capture path. Pure so it is unit-testable
/// without a live desktop.
fn named_backend(sc: &Value, what: &str) -> String {
    let w = sc
        .get("image")
        .and_then(|i| i.get("w"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    assert!(w > 0, "{what} must return image bytes, got: {sc}");
    let backend = sc
        .get("capture")
        .and_then(|c| c.get("backend"))
        .and_then(|b| b.as_str())
        .unwrap_or("?");
    assert!(
        backend == "dxgi" || backend == "gdi",
        "backend must be dxgi or gdi, got: {backend}"
    );
    backend.to_string()
}

fn monitor_rects(sc: &Value) -> Vec<[i64; 4]> {
    sc.get("monitors")
        .and_then(|m| m.get("rects"))
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    let r = v.as_array()?;
                    let n = |i: usize| r.get(i).and_then(|x| x.as_i64());
                    Some([n(0)?, n(1)?, n(2)?, n(3)?])
                })
                .collect()
        })
        .unwrap_or_default()
}

fn probe_monitors(s: &mut Session, id: i64) -> (Value, Vec<[i64; 4]>) {
    let r = s.result(
        id,
        "screenshot",
        serde_json::json!({"region": [0, 0, 8, 8]}),
    );
    let sc = shot_of(&r, "monitor probe");
    let rects = monitor_rects(&sc);
    assert!(
        !rects.is_empty(),
        "a live capture must report at least one monitor, got: {sc}"
    );
    (sc, rects)
}

#[test]
fn monitor_scope_reports_every_display_and_serves_a_region() {
    if !live() {
        return;
    }
    let mut s = Session::spawn();
    let (sc0, rects) = probe_monitors(&mut s, 1);
    let b0 = named_backend(&sc0, "monitor probe");
    let r = rects[0];
    let w = (r[2] - r[0]).min(320);
    let h = (r[3] - r[1]).min(240);
    assert!(
        w > 0 && h > 0,
        "monitor 0 must have a positive area, got: {r:?}"
    );
    let sc = shot_of(
        &s.result(
            2,
            "screenshot",
            serde_json::json!({"region": [r[0], r[1], r[0] + w, r[1] + h]}),
        ),
        "monitor 0 region",
    );
    assert_eq!(
        sc["source"]["w"],
        serde_json::json!(w),
        "region width must be served as asked, got: {sc}"
    );
    assert_eq!(
        sc["source"]["h"],
        serde_json::json!(h),
        "region height must be served as asked, got: {sc}"
    );
    let b1 = named_backend(&sc, "monitor 0 region");
    println!(
        "MONITOR_OK displays={} region={w}x{h} backend {b0}->{b1}",
        rects.len()
    );
}

/// Windows-desktop-only case: preferring DXGI on an interactive desktop is a
/// real user-facing property, so the original assertion lives on here.
/// `IDXGIOutput1::DuplicateOutput` needs an interactive session a CI runner
/// does not have, so this case is named-skipped in CI and opt-in on a real
/// desktop. Tracked in docs/ENV-SUITES.md.
#[test]
fn monitor_scope_prefers_dxgi_on_interactive_desktop() {
    const GATE: &str = "PUPPET_DESKTOP_DXGI";
    if std::env::var(GATE).as_deref() != Ok("1") {
        println!("SKIP monitor_scope_prefers_dxgi_on_interactive_desktop: set {GATE}=1 on an interactive Windows desktop with DXGI support; headless runners fall back to gdi by design. Tracked in docs/ENV-SUITES.md");
        return;
    }
    let mut s = Session::spawn();
    let (_probe, rects) = probe_monitors(&mut s, 1);
    let r = rects[0];
    let sc = shot_of(
        &s.result(2, "screenshot", serde_json::json!({"region": r})),
        "monitor 0",
    );
    let b0 = named_backend(&sc, "monitor 0");
    assert_eq!(
        b0, "dxgi",
        "monitor 0 must be dxgi on an interactive desktop after the adapter fix, got backend={b0}, shot={sc}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shot(backend: &str, w: i64) -> Value {
        json!({"image": {"w": w, "h": 768}, "capture": {"backend": backend}})
    }

    #[test]
    fn named_backend_accepts_supported_stacks() {
        assert_eq!(named_backend(&shot("dxgi", 1024), "dxgi shot"), "dxgi");
        assert_eq!(named_backend(&shot("gdi", 1024), "gdi shot"), "gdi");
    }

    #[test]
    #[should_panic(expected = "backend must be dxgi or gdi")]
    fn named_backend_rejects_unknown_stack() {
        let _ = named_backend(&shot("bogus", 1024), "broken shot");
    }

    #[test]
    #[should_panic(expected = "must return image bytes")]
    fn named_backend_rejects_empty_capture() {
        let _ = named_backend(&shot("gdi", 0), "empty shot");
    }
}
