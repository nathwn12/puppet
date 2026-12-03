use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(15);
const SHORT: Duration = Duration::from_secs(2);
const MODERN: &str = "2026-07-28";

struct Session {
    child: Child,
    stdin: ChildStdin,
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

    fn write_line(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).expect("write frame");
        self.stdin.write_all(b"\n").expect("write newline");
        self.stdin.flush().expect("flush frame");
    }

    fn recv(&self, timeout: Duration) -> Option<Value> {
        self.rx
            .recv_timeout(timeout)
            .ok()
            .map(|line| serde_json::from_str(&line).expect("response is JSON"))
    }

    fn send_raw(&mut self, line: &str) -> Value {
        self.write_line(line);
        self.recv(TIMEOUT).expect("response in time")
    }

    fn send(&mut self, frame: &Value) -> Value {
        self.send_raw(&serde_json::to_string(frame).unwrap())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn frame(id: i64, method: &str, params: Value) -> Value {
    let mut p = params.as_object().cloned().unwrap_or_default();
    p.insert(
        "_meta".to_string(),
        serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": Value::Object(p),
    })
}

fn init_params(version: &str) -> Value {
    serde_json::json!({
        "protocolVersion": version,
        "capabilities": {},
        "clientInfo": {"name": "t", "version": "0"},
    })
}

fn assert_caps(result: &Value, what: &str) {
    assert_eq!(
        result.get("capabilities"),
        Some(&serde_json::json!({
            "tools": {"listChanged": false},
            "resources": {},
            "extensions": {"io.modelcontextprotocol/skills": {}}
        })),
        "{what} capabilities mismatch, got: {result}"
    );
}

fn assert_server_version(result: &Value, what: &str) {
    assert_eq!(
        result
            .get("serverInfo")
            .and_then(|i| i.get("name"))
            .and_then(|v| v.as_str()),
        Some("puppet"),
        "{what} serverInfo.name must be puppet, got: {result}"
    );
    assert_eq!(
        result
            .get("serverInfo")
            .and_then(|i| i.get("version"))
            .and_then(|v| v.as_str()),
        Some(env!("CARGO_PKG_VERSION")),
        "{what} serverInfo.version must be the crate version, got: {result}"
    );
}

fn assert_instructions(result: &Value, what: &str) {
    let ins = result
        .get("instructions")
        .and_then(|v| v.as_str())
        .expect("instructions present");
    assert!(!ins.is_empty(), "{what} instructions must be non-empty");
    assert!(
        ins.contains("puppet desktop-control MCP"),
        "{what} instructions must carry the product marker"
    );
    assert!(
        ins.contains("screen_x = source.x + round"),
        "{what} instructions must carry the coordinate formula"
    );
}

#[test]
fn discover_lists_modern_and_legacy_with_tools_only() {
    let mut s = Session::spawn();
    let resp = s.send(&frame(1, "server/discover", serde_json::json!({})));
    let result = resp.get("result").expect("server/discover has result");
    let supported = result
        .get("supportedVersions")
        .and_then(|v| v.as_array())
        .expect("supportedVersions array");
    let strs: Vec<&str> = supported.iter().filter_map(|v| v.as_str()).collect();
    for v in ["2025-06-18", "2025-11-25", "2026-07-28"] {
        assert!(
            strs.contains(&v),
            "supportedVersions must contain {v}, got: {strs:?}"
        );
    }
    for v in ["2024-11-05", "2025-03-26"] {
        assert!(
            !strs.contains(&v),
            "supportedVersions must not advertise {v} (batching not implemented), got: {strs:?}"
        );
    }
    assert_caps(result, "server/discover");
    assert_server_version(result, "server/discover");
    assert_instructions(result, "server/discover");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "modern server/discover must carry resultType complete, got: {result}"
    );
}

fn meta_params(extra: Value) -> Value {
    let mut m = extra.as_object().cloned().unwrap_or_default();
    m.insert(
        "_meta".to_string(),
        serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    Value::Object(m)
}

#[test]
fn tools_list_modern_carries_result_type() {
    let mut s = Session::spawn();
    let params = meta_params(serde_json::json!({}));
    let resp = s.send(&frame(1, "tools/list", params));
    let result = resp.get("result").expect("tools/list has result");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "modern tools/list must carry resultType complete, got: {result}"
    );
}

#[test]
fn completion_metadata_on_complete_results() {
    let mut s = Session::spawn();

    // Real OpenCode 2.4.1 requires the full completion envelope on a modern
    // tools/list: resultType, ttlMs and cacheScope, all three.
    let resp = s.send(&frame(1, "tools/list", meta_params(serde_json::json!({}))));
    let result = resp.get("result").expect("modern tools/list has result");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "modern tools/list must keep resultType complete, got: {result}"
    );
    assert_eq!(
        result.get("ttlMs").and_then(|v| v.as_i64()),
        Some(0),
        "modern tools/list must carry ttlMs:0, got: {result}"
    );
    assert_eq!(
        result.get("cacheScope").and_then(|v| v.as_str()),
        Some("private"),
        "modern tools/list must carry cacheScope:private, got: {result}"
    );

    // Every complete tools/list result carries the envelope, handshake or not.
    let resp = s.send(&frame(2, "tools/list", serde_json::json!({})));
    let result = resp.get("result").expect("tools/list has result");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "tools/list must carry resultType complete, got: {result}"
    );
    assert_eq!(
        result.get("ttlMs").and_then(|v| v.as_i64()),
        Some(0),
        "tools/list must carry ttlMs:0, got: {result}"
    );
    assert_eq!(
        result.get("cacheScope").and_then(|v| v.as_str()),
        Some("private"),
        "tools/list must carry cacheScope:private, got: {result}"
    );

    // server/discover carries the same completion envelope.
    let resp = s.send(&frame(3, "server/discover", serde_json::json!({})));
    let result = resp.get("result").expect("server/discover has result");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "server/discover must keep resultType complete, got: {result}"
    );
    assert_eq!(
        result.get("ttlMs").and_then(|v| v.as_i64()),
        Some(0),
        "server/discover must carry ttlMs:0, got: {result}"
    );
    assert_eq!(
        result.get("cacheScope").and_then(|v| v.as_str()),
        Some("private"),
        "server/discover must carry cacheScope:private, got: {result}"
    );

    // tools/call is preserved on both paths: no cache metadata here.
    let resp = s.send(&frame(
        4,
        "tools/call",
        serde_json::json!({"name": "list_windows", "arguments": {}}),
    ));
    let result = resp.get("result").expect("legacy tools/call has result");
    for field in ["ttlMs", "cacheScope"] {
        assert!(
            result.get(field).is_none(),
            "legacy tools/call must not carry {field}, got: {result}"
        );
    }
    let resp = s.send(&frame(
        5,
        "tools/call",
        meta_params(serde_json::json!({"name": "list_windows", "arguments": {}})),
    ));
    let result = resp.get("result").expect("modern tools/call has result");
    assert_eq!(
        result.get("resultType").and_then(|v| v.as_str()),
        Some("complete"),
        "modern tools/call must keep resultType complete, got: {result}"
    );
    for field in ["ttlMs", "cacheScope"] {
        assert!(
            result.get(field).is_none(),
            "modern tools/call must not carry {field}, got: {result}"
        );
    }
}

#[test]
fn tools_call_result_type_always() {
    let mut s = Session::spawn();
    for (id, params) in [
        (
            2,
            serde_json::json!({"name": "list_windows", "arguments": {}}),
        ),
        (
            3,
            meta_params(serde_json::json!({"name": "list_windows", "arguments": {}})),
        ),
    ] {
        let resp = s.send(&frame(id, "tools/call", params));
        let result = resp.get("result").expect("tools/call has result");
        assert_eq!(
            result.get("resultType").and_then(|v| v.as_str()),
            Some("complete"),
            "every tools/call result MUST carry resultType complete (2026-07-28 Basic), got: {result}"
        );
        assert!(
            result.get("content").and_then(|v| v.as_array()).is_some(),
            "tools/call must carry a content block, got: {result}"
        );
    }
}

#[test]
fn unsupported_per_request_version_rejected() {
    let mut s = Session::spawn();
    let mut m = serde_json::Map::new();
    m.insert(
        "_meta".to_string(),
        serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "2099-01-01",
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    let resp = s.send(&frame(4, "tools/list", Value::Object(m)));
    let err = resp.get("error").expect("unsupported version is an error");
    assert_eq!(err.get("code").and_then(|v| v.as_i64()), Some(-32022));
    let data = err.get("data").expect("error carries data");
    assert_eq!(
        data.get("requested").and_then(|v| v.as_str()),
        Some("2099-01-01"),
        "data.requested must echo the rejected version, got: {data}"
    );
    let supported = data
        .get("supported")
        .and_then(|v| v.as_array())
        .expect("data.supported array");
    assert!(!supported.is_empty(), "data.supported must be non-empty");
}

#[test]
fn removed_capabilities_are_method_not_found() {
    let mut s = Session::spawn();
    for (n, method) in [
        (5, "prompts/list"),
        (7, "resources/templates/list"),
        (8, "logging/setLevel"),
    ] {
        let resp = s.send(&frame(n, method, serde_json::json!({})));
        let err = resp
            .get("error")
            .unwrap_or_else(|| panic!("{method} must be an error, got: {resp}"));
        assert_eq!(
            err.get("code").and_then(|v| v.as_i64()),
            Some(-32601),
            "{method} must be Method not found, got: {resp}"
        );
    }
}

fn assert_invalid_request(resp: &Value, what: &str) {
    assert_eq!(
        resp.get("error")
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_i64()),
        Some(-32600),
        "{what} must be Invalid Request, got: {resp}"
    );
}

#[test]
fn resources_list_answers_when_capability_advertised() {
    let mut s = Session::spawn();
    let discover = s.send(&frame(1, "server/discover", serde_json::json!({})));
    assert!(
        discover.get("result").is_some(),
        "server/discover must succeed without a handshake, got: {discover}"
    );
    let resp = s.send(&frame(2, "resources/list", serde_json::json!({})));
    let result = resp
        .get("result")
        .unwrap_or_else(|| panic!("resources/list must not be Method not found, got: {resp}"));
    let resources = result
        .get("resources")
        .and_then(|v| v.as_array())
        .expect("resources/list needs a resources array");
    assert!(
        !resources.is_empty(),
        "resources capability is advertised; list the embedded skill resources"
    );
    for r in resources {
        assert!(
            r.get("uri").and_then(|v| v.as_str()).is_some(),
            "resource needs uri: {r}"
        );
        assert!(
            r.get("name").and_then(|v| v.as_str()).is_some(),
            "resource needs name: {r}"
        );
    }
}

#[test]
fn strict_framing_rejects_batch_bad_jsonrpc_and_scalar() {
    let mut s = Session::spawn();
    let resp = s.send_raw(r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"}]"#);
    assert_invalid_request(&resp, "batch array");
    assert_eq!(resp.get("id"), Some(&Value::Null));
    let resp = s.send_raw(r#"{"jsonrpc":"1.0","id":21,"method":"tools/list"}"#);
    assert_invalid_request(&resp, "jsonrpc 1.0 frame");
    let resp = s.send_raw("42");
    assert_invalid_request(&resp, "scalar frame");
    let resp = s.send_raw("{bad json");
    assert_eq!(
        resp.get("error")
            .and_then(|e| e.get("code"))
            .and_then(|v| v.as_i64()),
        Some(-32700),
        "malformed JSON must be a Parse error, got: {resp}"
    );
}

#[test]
fn strict_framing_method_shape_never_dropped() {
    let mut s = Session::spawn();
    s.write_line(r#"{"jsonrpc":"2.0","id":9}"#);
    let resp = s
        .recv(SHORT)
        .expect("method-less frame with id must get a reply, not silence");
    assert_invalid_request(&resp, "method-less frame");
    s.write_line(r#"{"jsonrpc":"2.0","id":22,"method":5}"#);
    let resp = s
        .recv(SHORT)
        .expect("non-string method must get a reply, not silence");
    assert_invalid_request(&resp, "non-string method");
}

#[test]
fn notification_gets_no_response() {
    let mut s = Session::spawn();
    s.write_line(r#"{"jsonrpc":"2.0","method":"tools/list"}"#);
    s.write_line(r#"{"jsonrpc":"2.0","id":30,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#);
    let resp = s
        .recv(TIMEOUT)
        .expect("tools/list after notification replies");
    assert_eq!(
        resp.get("id").and_then(|v| v.as_i64()),
        Some(30),
        "only the tools/list response may arrive, got: {resp}"
    );
    assert!(
        s.recv(SHORT).is_none(),
        "notification must not produce an extra line"
    );
}

// Spec 2026-07-28, changelog Major 1-2 (https://modelcontextprotocol.io/specification/2026-07-28/changelog):
// the initialize/notifications/initialized handshake and ping are REMOVED.
#[test]
fn removed_handshake_and_ping_are_method_not_found() {
    let mut s = Session::spawn();
    for (n, method, params) in [
        (1, "initialize", init_params(MODERN)),
        (2, "ping", serde_json::json!({})),
    ] {
        let resp = s.send(&frame(n, method, params));
        let err = resp
            .get("error")
            .unwrap_or_else(|| panic!("{method} must be rejected by 2026-07-28, got: {resp}"));
        assert_eq!(
            err.get("code").and_then(|v| v.as_i64()),
            Some(-32601),
            "{method} must be Method not found, got: {resp}"
        );
    }
}

// Spec 2026-07-28 Basic > Responses > Result Responses: every result MUST
// include resultType (https://modelcontextprotocol.io/specification/2026-07-28/basic).
#[test]
fn every_result_carries_result_type() {
    let mut s = Session::spawn();
    let listed = s.send(&frame(
        1,
        "resources/list",
        meta_params(serde_json::json!({})),
    ));
    let uri = listed["result"]["resources"][0]["uri"]
        .as_str()
        .expect("a resource uri to read")
        .to_string();
    let cases: Vec<(i64, &str, Value)> = vec![
        (2, "server/discover", serde_json::json!({})),
        (3, "tools/list", serde_json::json!({})),
        (4, "tools/list", meta_params(serde_json::json!({}))),
        (5, "resources/list", meta_params(serde_json::json!({}))),
        (
            6,
            "resources/read",
            meta_params(serde_json::json!({ "uri": uri.clone() })),
        ),
        (7, "skills/list", meta_params(serde_json::json!({}))),
        (
            8,
            "skills/get",
            meta_params(serde_json::json!({ "uri": uri })),
        ),
        (
            9,
            "tools/call",
            serde_json::json!({ "name": "cursor", "arguments": {} }),
        ),
        (
            10,
            "tools/call",
            meta_params(serde_json::json!({ "name": "cursor", "arguments": {} })),
        ),
    ];
    for (id, method, params) in cases {
        let resp = s.send(&frame(id, method, params));
        let result = resp
            .get("result")
            .unwrap_or_else(|| panic!("{method} must return a result, got: {resp}"));
        assert_eq!(
            result.get("resultType").and_then(|v| v.as_str()),
            Some("complete"),
            "{method} result MUST carry resultType complete (2026-07-28 Basic), got: {result}"
        );
    }
}

// Spec 2026-07-28 server/utilities/caching: complete results from
// server/discover, tools/list, resources/list and resources/read MUST carry
// ttlMs >= 0 and one cacheScope shared across all pages.
#[test]
fn complete_list_results_carry_caching_hints() {
    let mut s = Session::spawn();
    let listed = s.send(&frame(
        1,
        "resources/list",
        meta_params(serde_json::json!({})),
    ));
    let uri = listed["result"]["resources"][0]["uri"]
        .as_str()
        .expect("a resource uri to read")
        .to_string();
    let cases: Vec<(i64, &str, Value)> = vec![
        (2, "server/discover", serde_json::json!({})),
        (3, "tools/list", serde_json::json!({})),
        (4, "tools/list", meta_params(serde_json::json!({}))),
        (5, "resources/list", meta_params(serde_json::json!({}))),
        (
            6,
            "resources/read",
            meta_params(serde_json::json!({ "uri": uri })),
        ),
    ];
    let mut scopes: Vec<String> = Vec::new();
    for (id, method, params) in cases {
        let resp = s.send(&frame(id, method, params));
        let result = resp
            .get("result")
            .unwrap_or_else(|| panic!("{method} must return a result, got: {resp}"));
        assert_eq!(
            result.get("resultType").and_then(|v| v.as_str()),
            Some("complete"),
            "{method} must be complete before it can carry caching hints, got: {result}"
        );
        let ttl = result
            .get("ttlMs")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| panic!("{method} MUST carry ttlMs, got: {result}"));
        assert!(ttl >= 0, "{method} ttlMs MUST be >= 0, got: {ttl}");
        let scope = result
            .get("cacheScope")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("{method} MUST carry cacheScope, got: {result}"));
        assert!(!scope.is_empty(), "{method} cacheScope cannot be empty");
        scopes.push(scope.to_string());
    }
    assert!(
        scopes.windows(2).all(|w| w[0] == w[1]),
        "cacheScope MUST be the same across all pages, got: {scopes:?}"
    );
}

// 2026-07-28 Basic > General fields > _meta (section s23):
// io.modelcontextprotocol/protocolVersion and io.modelcontextprotocol/clientCapabilities
// are required on every request; a missing one is -32602 (Invalid params).
// https://modelcontextprotocol.io/specification/2026-07-28/basic
#[test]
fn missing_required_meta_is_invalid_params() {
    let mut s = Session::spawn();
    let cases = [
        (
            r#"{"jsonrpc":"2.0","id":41,"method":"tools/list","params":{}}"#,
            "no _meta",
        ),
        (
            r#"{"jsonrpc":"2.0","id":42,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
            "protocolVersion only",
        ),
        (
            r#"{"jsonrpc":"2.0","id":43,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{}}}}"#,
            "clientCapabilities only",
        ),
    ];
    for (raw, what) in cases {
        let resp = s.send_raw(raw);
        let err = resp
            .get("error")
            .unwrap_or_else(|| panic!("{what} must be -32602, got: {resp}"));
        assert_eq!(
            err.get("code").and_then(|v| v.as_i64()),
            Some(-32602),
            "{what} must be Invalid params, got: {resp}"
        );
        let required = err["data"]["required"]
            .as_array()
            .expect("error data lists required fields");
        let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            names.contains(&"io.modelcontextprotocol/protocolVersion")
                && names.contains(&"io.modelcontextprotocol/clientCapabilities"),
            "{what} must name both required _meta fields, got: {required:?}"
        );
    }
    let ok = s.send_raw(
        r#"{"jsonrpc":"2.0","id":44,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
    );
    assert!(
        ok.get("result").is_some(),
        "a request carrying both required _meta fields must succeed, got: {ok}"
    );
}
