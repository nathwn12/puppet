use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::{Map, Value};

const TIMEOUT: Duration = Duration::from_secs(15);

const ACTION_TYPES: [&str; 8] = [
    "click",
    "invoke",
    "key",
    "move_window",
    "resize_window",
    "set_value",
    "type",
    "wait_for",
];

const CLAIMS: &str = include_str!("../src/claims.rs");

fn table_body(name: &str) -> &'static str {
    let at = CLAIMS
        .find(&format!("pub const {name}:"))
        .unwrap_or_else(|| panic!("claims.rs must declare {name}"));
    let rest = &CLAIMS[at..];
    let eq = rest
        .find('=')
        .unwrap_or_else(|| panic!("{name} must be a declaration"));
    let open = eq
        + rest[eq..]
            .find('[')
            .unwrap_or_else(|| panic!("{name} must be a bracketed table"))
        + 1;
    let close = rest[open..]
        .find("\n];")
        .map(|i| open + i)
        .unwrap_or_else(|| panic!("{name} table must close with ];"));
    &rest[open..close]
}

fn quoted(fragment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = fragment;
    while let Some(i) = rest.find('"') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('"') else { break };
        out.push(after[..j].to_string());
        rest = &after[j + 1..];
    }
    out
}

fn claims_rows(name: &str, arity: usize) -> Vec<Vec<String>> {
    let values = quoted(table_body(name));
    assert_eq!(
        values.len() % arity,
        0,
        "{name} must be whole {arity}-field rows"
    );
    values.chunks(arity).map(|c| c.to_vec()).collect()
}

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

    fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });
        let line = serde_json::to_string(&frame).unwrap();
        self.stdin.write_all(line.as_bytes()).expect("write");
        self.stdin.write_all(b"\n").expect("newline");
        self.stdin.flush().expect("flush");
        let resp: Value = self
            .rx
            .recv_timeout(TIMEOUT)
            .ok()
            .map(|l| serde_json::from_str(&l).expect("response is JSON"))
            .expect("response in time");
        resp.get("result")
            .cloned()
            .unwrap_or_else(|| panic!("{method} must succeed, got: {resp}"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn list_tools() -> Vec<Value> {
    let mut s = Session::spawn();
    let frame = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {},
    });
    let line = serde_json::to_string(&frame).unwrap();
    s.stdin.write_all(line.as_bytes()).expect("write");
    s.stdin.write_all(b"\n").expect("newline");
    s.stdin.flush().expect("flush");
    let resp: Value =
        s.rx.recv_timeout(TIMEOUT)
            .ok()
            .map(|l| serde_json::from_str(&l).expect("response is JSON"))
            .expect("tools/list in time");
    resp.get("result")
        .and_then(|r| r.get("tools"))
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_else(|| panic!("tools/list must carry tools, got: {resp}"))
}

fn tool<'a>(tools: &'a [Value], name: &str) -> &'a Map<String, Value> {
    tools
        .iter()
        .find(|t| t.get("name").and_then(|n| n.as_str()) == Some(name))
        .and_then(|t| t.as_object())
        .unwrap_or_else(|| panic!("tools/list must contain {name}"))
}

fn input_schema(t: &Map<String, Value>) -> &Map<String, Value> {
    t.get("inputSchema")
        .and_then(|s| s.as_object())
        .unwrap_or_else(|| panic!("{} must carry inputSchema", t["name"]))
}

fn union_variants<'a>(schema: &'a Value, root: &'a Value) -> Vec<&'a Map<String, Value>> {
    let resolve = |v: &'a Value| -> Option<&'a Map<String, Value>> {
        let o = v.as_object()?;
        if let Some(r) = o.get("$ref").and_then(|r| r.as_str()) {
            let path = r.strip_prefix("#/").unwrap_or(r);
            let mut cur = root;
            for seg in path.split('/') {
                cur = cur.get(seg)?;
            }
            return cur.as_object();
        }
        Some(o)
    };
    let mut out = Vec::new();
    if let Some(o) = schema.as_object() {
        for key in ["oneOf", "anyOf"] {
            if let Some(arr) = o.get(key).and_then(|v| v.as_array()) {
                for v in arr {
                    if let Some(m) = resolve(v) {
                        out.push(m);
                    }
                }
            }
        }
    }
    out
}

fn variant_types(v: &Map<String, Value>) -> Vec<String> {
    let t = v
        .get("properties")
        .and_then(|p| p.get("type"))
        .unwrap_or_else(|| panic!("action variant must declare a type property, got: {v:?}"));
    if let Some(c) = t.get("const").and_then(|c| c.as_str()) {
        return vec![c.to_string()];
    }
    if let Some(e) = t.get("enum").and_then(|e| e.as_array()) {
        return e
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect();
    }
    panic!("action variant type must use const/enum, got: {t}");
}

#[test]
fn every_tool_carries_truthful_annotations() {
    let tools = list_tools();
    assert_eq!(tools.len(), 5, "five tools expected");
    for t in &tools {
        let o = t.as_object().expect("tool object");
        let name = o.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        let title = o.get("title").and_then(|v| v.as_str()).unwrap_or("");
        assert!(!title.is_empty(), "{name} must keep its title");
        let a = o
            .get("annotations")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("{name} must carry annotations"));
        assert_eq!(
            a.get("title").and_then(|v| v.as_str()),
            Some(title),
            "{name} annotations.title must match"
        );
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                a.get(hint).and_then(|v| v.as_bool()).is_some(),
                "{name} annotations must carry boolean {hint}"
            );
        }
        let (ro, dest, idem, open) = (
            a["readOnlyHint"].as_bool().unwrap(),
            a["destructiveHint"].as_bool().unwrap(),
            a["idempotentHint"].as_bool().unwrap(),
            a["openWorldHint"].as_bool().unwrap(),
        );
        assert!(!open, "{name} never touches the open world");
        match name {
            "screenshot" => {
                assert!(!ro, "{name} writes to out, so it is not read-only");
                assert!(dest, "{name} can replace a file with overwrite:true");
                assert!(!idem, "{name} is not idempotent (an existing out refuses)");
            }
            "list_windows" | "elements" => {
                assert!(ro, "{name} is read-only");
                assert!(!dest, "{name} is not destructive");
                assert!(idem, "{name} is idempotent");
            }
            "do" => {
                assert!(!ro, "{name} mutates");
                assert!(dest, "{name} is destructive");
                assert!(!idem, "{name} is not idempotent");
            }
            "ocr" => {
                assert!(ro, "{name} never writes desktop or files");
                assert!(!dest, "{name} is not destructive");
                assert!(!idem, "{name} arms and stops watchers");
            }
            other => panic!("unexpected tool {other}"),
        }
    }
}

#[test]
fn do_actions_schema_declares_all_lite_types() {
    let tools = list_tools();
    let t = tool(&tools, "do");
    let schema = input_schema(t);
    let actions = &schema["properties"]["actions"];
    assert_eq!(
        actions.get("minItems"),
        Some(&Value::from(1)),
        "do.actions must require a non-empty batch"
    );
    let items = actions.get("items").expect("do.actions.items");
    let root = Value::Object(t.clone());
    let variants = union_variants(items, &root);
    let mut types: Vec<String> = variants.iter().flat_map(|v| variant_types(v)).collect();
    types.sort();
    let mut want: Vec<String> = ACTION_TYPES.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(
        types, want,
        "do.actions.items must cover exactly the 8 lite runtime types"
    );
    for v in &variants {
        let req = v
            .get("required")
            .and_then(|r| r.as_array())
            .unwrap_or_else(|| panic!("variant must require type, got: {v:?}"));
        assert!(
            req.iter().any(|x| x.as_str() == Some("type")),
            "variant must require type, got: {v:?}"
        );
    }
    for gone in [
        "desktop",
        "background",
        "background_args",
        "allow_foreground",
        "allow_cursor",
        "allow_clipboard",
    ] {
        assert!(
            schema["properties"].get(gone).is_none(),
            "do schema must not declare the removed {gone} argument"
        );
    }
}

fn quoted_before(fragment: &str, marker: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = fragment;
    while let Some(i) = rest.find(marker) {
        let tail = &rest[i + marker.len()..];
        if let Some(end) = tail.find(')') {
            found.extend(quoted(&tail[..end]));
        }
        rest = &rest[i + marker.len()..];
    }
    found
}

#[test]
fn runtime_verb_set_matches_tool_do_schema_both_directions() {
    let tools = list_tools();
    let t = tool(&tools, "do");
    let items = &input_schema(t)["properties"]["actions"]["items"];
    let root = Value::Object(t.clone());
    let mut schema_types: Vec<String> = union_variants(items, &root)
        .iter()
        .flat_map(|v| variant_types(v))
        .collect();
    schema_types.sort();
    schema_types.dedup();
    let src = include_str!("../src/burst.rs");
    let prod = src.split("#[cfg(test)]").next().expect("burst prod part");
    let start = prod
        .find("fn action_allowed_keys")
        .expect("burst must declare action_allowed_keys");
    let after = &prod[start..];
    let end = after
        .find("\nfn base_entry")
        .expect("action_allowed_keys body");
    let body = &after[..end];
    let mut allowed: Vec<String> = Vec::new();
    for line in body.lines() {
        if let Some(at) = line.find("=>") {
            allowed.extend(quoted(&line[..at]));
        }
    }
    allowed.sort();
    allowed.dedup();
    assert_eq!(
        allowed, schema_types,
        "action_allowed_keys verbs must equal TOOL_DO variants in both directions"
    );
    let mut dispatch: Vec<String> = Vec::new();
    {
        let mut rest = prod;
        while let Some(i) = rest.find("typ == \"") {
            let tail = &rest[i + "typ == \"".len()..];
            let stop = tail.find('"').expect("closing quote");
            dispatch.push(tail[..stop].to_string());
            rest = &tail[stop..];
        }
    }
    dispatch.extend(quoted_before(prod, "matches!(typ,"));
    dispatch.sort();
    dispatch.dedup();
    assert_eq!(
        dispatch, schema_types,
        "burst dispatch verbs must equal TOOL_DO variants in both directions"
    );
    for alias in ["move", "resize"] {
        assert!(
            !allowed.iter().any(|v| v == alias),
            "{alias} must not be allowed"
        );
        assert!(
            !dispatch.iter().any(|v| v == alias),
            "{alias} must not dispatch"
        );
        assert!(
            !schema_types.iter().any(|v| v == alias),
            "{alias} must not be declared"
        );
    }
}

#[test]
fn move_resize_verbs_live_in_do_lite() {
    let tools = list_tools();
    let t = tool(&tools, "do");
    let schema = input_schema(t);
    let items = &schema["properties"]["actions"]["items"];
    let root = Value::Object(t.clone());
    let variants = union_variants(items, &root);
    let fin = |typ: &str| {
        variants
            .iter()
            .find(|v| variant_types(v).iter().any(|x| x == typ))
            .unwrap_or_else(|| panic!("do must declare a {typ} variant"))
    };
    let mv = fin("move_window");
    for k in ["x", "y"] {
        assert!(
            mv["properties"].get(k).is_some(),
            "move_window must declare {k}"
        );
    }
    let rz = fin("resize_window");
    for k in ["width", "height"] {
        assert!(
            rz["properties"].get(k).is_some(),
            "resize_window must declare {k}"
        );
    }
}

#[test]
fn screenshot_schema_states_real_bounds() {
    let tools = list_tools();
    let t = tool(&tools, "screenshot");
    let schema = input_schema(t);
    let fmt = &schema["properties"]["fmt"];
    let mut kinds: Vec<String> = fmt
        .get("enum")
        .and_then(|e| e.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    kinds.sort();
    assert_eq!(kinds, ["jpeg", "jpg", "png"], "screenshot fmt enum");
    let q = &schema["properties"]["quality"];
    assert_eq!(q.get("minimum"), Some(&Value::from(1)), "quality floor");
    assert_eq!(q.get("maximum"), Some(&Value::from(100)), "quality ceiling");
    let region = serde_json::to_string(&schema["properties"]["region"]).unwrap();
    assert!(
        region.contains("\"minItems\":4") || region.contains("\"minItems\": 4"),
        "region must declare length 4, got: {region}"
    );
    assert!(
        region.contains("\"maxItems\":4") || region.contains("\"maxItems\": 4"),
        "region must declare length 4, got: {region}"
    );
    for (k, want) in [("grid", "boolean"), ("allow_crop_fallback", "boolean")] {
        let s = serde_json::to_string(&schema["properties"][k]).unwrap();
        assert!(
            s.contains(want),
            "screenshot.{k} must declare {want}, got: {s}"
        );
    }
    let overwrite = serde_json::to_string(&schema["properties"]["overwrite"]).unwrap();
    assert!(
        overwrite.contains("boolean"),
        "screenshot.overwrite must declare boolean, got: {overwrite}"
    );
    for gone in ["display", "elements"] {
        assert!(
            schema["properties"].get(gone).is_none(),
            "screenshot.{gone} is removed in the lite surface"
        );
    }
    let max_px = serde_json::to_string(&schema["properties"]["max_px"]).unwrap();
    assert!(
        max_px.contains("\"maximum\":1280") || max_px.contains("\"maximum\": 1280"),
        "screenshot.max_px must cap at 1280, got: {max_px}"
    );
}

#[test]
fn capture_defaults_are_jpeg_and_bounded() {
    let tools = list_tools();
    let shot = input_schema(tool(&tools, "screenshot"));
    assert_eq!(
        shot["properties"]["fmt"].get("default"),
        Some(&Value::from("jpeg")),
        "screenshot.fmt must default to jpeg"
    );
    assert_eq!(
        shot["properties"]["max_px"].get("default"),
        Some(&Value::from(800)),
        "screenshot.max_px must default to 800"
    );
}

#[test]
fn elements_schema_requires_a_target() {
    let tools = list_tools();
    let t = tool(&tools, "elements");
    let schema = input_schema(t);

    let desc = t
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(
        !desc.is_empty() && desc.matches('.').count() == 1,
        "elements description must be one sentence, got: {desc}"
    );
    for key in ["title", "hwnd", "target"] {
        assert!(
            schema["properties"].get(key).is_some(),
            "elements must keep the {key} argument"
        );
    }
    assert_eq!(
        schema["properties"]["detail"].get("type"),
        Some(&Value::from("boolean")),
        "elements.detail stays boolean"
    );
}

#[test]
fn p2a_output_schemas_unchanged_in_shape() {
    let tools = list_tools();
    let expect: &[(&str, &[&str])] = &[
        (
            "screenshot",
            &[
                "image", "source", "scale", "monitors", "cursor", "capture", "formula",
            ],
        ),
        ("list_windows", &["windows"]),
        (
            "do",
            &[
                "results",
                "total_ms",
                "sendinput_calls",
                "sendinput_ms",
                "events",
                "focus_before",
                "focus_after",
            ],
        ),
        (
            "elements",
            &[
                "backend",
                "truncated",
                "rect_space",
                "elements",
                "uia_available",
                "empty",
                "depth_capped",
                "depth_limit",
            ],
        ),
    ];
    for (name, required) in expect {
        let t = tool(&tools, name);
        let out = t
            .get("outputSchema")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("{name} must keep its outputSchema"));
        let props = out
            .get("properties")
            .and_then(|v| v.as_object())
            .unwrap_or_else(|| panic!("{name} outputSchema needs properties"));
        assert!(
            !props.is_empty(),
            "{name} outputSchema.properties non-empty"
        );
        let mut req: Vec<&str> = out
            .get("required")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        req.sort();
        let mut want: Vec<&str> = required.to_vec();
        want.sort();
        assert_eq!(req, want, "{name} outputSchema.required shape");
        assert!(
            !serde_json::to_string(t)
                .unwrap()
                .contains("x-fastmcp-wrap-result"),
            "{name} must not regain x-fastmcp-wrap-result"
        );
    }
}

#[test]
fn p2a_output_schemas_match_frozen_fixture() {
    let frozen: Value = serde_json::from_str(include_str!("fixtures/output_schemas_p2a.json"))
        .expect("frozen P2a outputSchema fixture must parse");
    let frozen = frozen.as_object().expect("fixture is a name->schema map");
    assert_eq!(
        {
            let mut names: Vec<&str> = frozen.keys().map(String::as_str).collect();
            names.sort();
            names
        },
        ["do", "elements", "list_windows", "screenshot"],
        "fixture must pin exactly the four P2a tools"
    );
    let tools = list_tools();
    for (name, want) in frozen {
        let t = tool(&tools, name);
        let got = t
            .get("outputSchema")
            .unwrap_or_else(|| panic!("{name} must keep its outputSchema"));
        assert_eq!(
            got, want,
            "{name} outputSchema must equal the frozen P2a value"
        );
    }
}

#[test]
fn every_lite_action_type_is_classified() {
    let tools = list_tools();
    let do_desc = tool(&tools, "do")
        .get("description")
        .and_then(|v| v.as_str())
        .expect("do must carry a description");
    let rows = claims_rows("REFUSALS", 3);

    let classified: Vec<String> = rows.iter().map(|r| r[0].clone()).collect();
    for verb in ACTION_TYPES {
        assert!(
            classified.iter().any(|v| v == verb),
            "claims REFUSALS must classify {verb}"
        );
    }
    assert!(!do_desc.is_empty(), "do must carry a description");
}

#[test]
fn no_description_documents_a_code_that_never_existed() {
    let dead = [
        "clipboard_write_required",
        "cursor_move_required",
        "foreground_required",
    ];
    let tools = list_tools();
    for t in &tools {
        let name = t.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        let desc = t.get("description").and_then(|d| d.as_str()).unwrap_or("");
        for code in dead {
            assert!(
                !desc.contains(code),
                "{name} documents {code}, which no code emits"
            );
        }
        let schema = serde_json::to_string(&t["inputSchema"]).unwrap();
        for code in dead {
            assert!(
                !schema.contains(code),
                "{name}'s inputSchema documents {code}, which no code emits"
            );
        }
    }
}

const TOOL_BUDGETS: [(&str, usize); 5] = [
    ("screenshot", 4000),
    ("list_windows", 1400),
    ("do", 6000),
    ("elements", 3200),
    ("ocr", 3200),
];
const BUDGET_SUM: usize = 12800;

fn tool_const(name: &str) -> String {
    let src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/schemas.rs"),
    )
    .expect("src/schemas.rs must be readable");
    let prefix = format!("pub const TOOL_{}: &str = r#\"", name.to_uppercase());
    let at = src
        .find(&prefix)
        .unwrap_or_else(|| panic!("schemas.rs must declare TOOL_{}", name.to_uppercase()));
    let rest = &src[at + prefix.len()..];
    let end = rest
        .find("\"#;")
        .unwrap_or_else(|| panic!("TOOL_{} must close with \"#;", name.to_uppercase()));
    rest[..end].to_string()
}

fn claims_const(name: &str) -> String {
    let at = CLAIMS
        .find(&format!("pub const {name}:"))
        .unwrap_or_else(|| panic!("claims.rs must declare {name}"));
    quoted(&CLAIMS[at..])
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{name} must carry a string value"))
}

#[test]
fn tool_consts_fit_their_byte_budgets() {
    let mut sum = 0;
    for (name, budget) in TOOL_BUDGETS {
        let len = tool_const(name).len();
        sum += len;
        assert!(
            len <= budget,
            "TOOL_{} is {len} bytes, over its {budget}-byte budget (W1.4)",
            name.to_uppercase()
        );
    }
    assert!(
        sum <= BUDGET_SUM,
        "the tool schema consts total {sum} bytes, over the {BUDGET_SUM}-byte surface budget"
    );
    println!("BUDGET_OK sum={sum}");
}

#[test]
fn the_lite_surface_keeps_the_load_bearing_claims() {
    let mut s = Session::spawn();
    let init = s.call(
        1,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "schema_truth", "version": "0"},
        }),
    );
    let instructions = init
        .get("instructions")
        .and_then(|v| v.as_str())
        .expect("initialize must carry instructions")
        .to_string();
    assert!(
        instructions.lines().count() <= 5,
        "instructions must be at most 5 lines, got: {instructions:?}"
    );
    let list = s.call(2, "tools/list", serde_json::json!({}));
    let tools = list["tools"].as_array().expect("tools/list tools").clone();
    assert_eq!(tools.len(), 5, "five lite tools expected");
    let do_desc = tools
        .iter()
        .find(|t| t["name"] == "do")
        .and_then(|t| t["description"].as_str())
        .expect("do description")
        .to_string();
    let elements_desc = tools
        .iter()
        .find(|t| t["name"] == "elements")
        .and_then(|t| t["description"].as_str())
        .expect("elements description")
        .to_string();
    let surface = format!(
        "{instructions}\n{}\n",
        tools
            .iter()
            .filter_map(|t| t["description"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let coord = claims_const("COORD_RULE");
    assert!(
        surface.contains(&coord),
        "the lite surface must not drop the coordinate rule"
    );
    assert!(
        surface.contains("no focus steal"),
        "the lite surface must keep the no-steal claim"
    );
    assert!(
        surface.contains("the pointer is never in the pixels"),
        "the lite surface must keep the pointer claim"
    );
    assert!(
        do_desc.contains("expect_fp") && elements_desc.contains("fingerprint"),
        "do must state expect_fp and elements must state fingerprint"
    );
    for row in claims_rows("REFUSALS", 3) {
        assert!(
            ACTION_TYPES.contains(&row[0].as_str()),
            "REFUSALS must classify only lite verbs, got: {row:?}"
        );
    }
}

#[test]
fn the_fingerprint_prose_names_the_fingerprint() {
    let tools = list_tools();
    let elements = tool(&tools, "elements");
    let desc = elements
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or_else(|| panic!("elements must carry a description"));
    assert!(
        desc.contains("fingerprint") && desc.contains("ref"),
        "elements description must name ref and fingerprint, got: {desc}"
    );
    let do_tool = tool(&tools, "do");
    let do_desc = do_tool
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or_else(|| panic!("do must carry a description"));
    assert!(
        do_desc.contains("expect_fp"),
        "do description must name expect_fp, got: {do_desc}"
    );
}

#[test]
fn ocr_schema_declares_actions_and_limits() {
    let tools = list_tools();
    let t = tool(&tools, "ocr");
    let schema = input_schema(t);
    let action = &schema["properties"]["action"];
    let kinds: Vec<&str> = action["enum"]
        .as_array()
        .expect("ocr action enum")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["read", "watch", "latest", "wait_for", "stop", "list"],
        "ocr must declare exactly the six actions"
    );
    assert_eq!(action.get("default"), Some(&Value::from("read")));
    for key in [
        "target",
        "window",
        "region",
        "language",
        "id",
        "interval_ms",
        "ring_size",
        "timeout_ms",
        "since_seq",
    ] {
        assert!(
            schema["properties"].get(key).is_some(),
            "ocr schema needs {key}"
        );
    }
    assert_eq!(
        schema["properties"]["interval_ms"].get("minimum"),
        Some(&Value::from(100))
    );
    assert_eq!(
        schema["properties"]["ring_size"].get("maximum"),
        Some(&Value::from(64))
    );
    assert_eq!(
        schema.get("additionalProperties"),
        Some(&Value::from(false))
    );
    let out = t["outputSchema"]["properties"]
        .as_object()
        .expect("ocr output properties");
    for key in [
        "ok", "action", "backend", "engine", "source", "watcher", "watchers", "result",
    ] {
        assert!(out.contains_key(key), "ocr output schema needs {key}");
    }
    let desc = t["description"].as_str().expect("ocr description");
    assert!(desc.matches('.').count() == 1 && desc.ends_with('.'));
}
