use serde_json::{Map, Value};

/// `delivery:"sendinput"` or `allow_foreground:true` was asked for: the
/// background-only policy forbids every foreground act (SendInput,
/// SetForegroundWindow, focus, maximize) — the owner may be playing a
/// fullscreen game, so puppet works purely in the background or says it
/// cannot. Nothing was sent.
pub const NO_FOREGROUND_POLICY: &str = "no_foreground_policy";
/// A pointer act was asked for (`move`, or a click that needs a real
/// cursor): the background-only policy never moves the owner's pointer.
/// Posted mouse messages to a locked target stay available. Nothing was sent.
pub const NO_CURSOR_POLICY: &str = "no_cursor_policy";
pub const BACKGROUND_UNAVAILABLE: &str = "background_unavailable";
/// An element matched, but it has no on-screen rectangle, so there is no
/// pixel to aim at. Typed so a caller can tell it apart from "no such
/// control" and fix it by scrolling the control into view or using invoke.
pub const OFFSCREEN_ELEMENT: &str = "offscreen_element";
pub const TARGET_REQUIRED: &str = "target_required";
pub const UNSUPPORTED_VERB: &str = "unsupported_verb";

/// Which delivery path a verb takes. There is no foreground/input
/// variant: every acting verb is background-only or refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Uia,
    Posted,
    None,
}

/// Typed gate refusal, rendered as `"<code>: <message>"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateError {
    pub code: &'static str,
    pub message: String,
}

impl GateError {
    pub fn text(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }

    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("ok".to_string(), Value::from(false));
        m.insert("code".to_string(), Value::from(self.code));
        m.insert("error".to_string(), Value::from(self.text()));
        m
    }
}

pub(crate) fn no_foreground_policy(verb: &str) -> GateError {
    GateError {
        code: NO_FOREGROUND_POLICY,
        message: format!("{verb} refused: it would take the foreground; nothing was sent."),
    }
}

pub(crate) fn no_cursor_policy(verb: &str) -> GateError {
    GateError {
        code: NO_CURSOR_POLICY,
        message: format!("{verb} refused: it would move the pointer; nothing was sent."),
    }
}

pub(crate) fn unsupported_verb(verb: &str) -> GateError {
    GateError {
        code: UNSUPPORTED_VERB,
        message: format!("{verb} refused: not a lite verb (invoke, click, type, key, set_value, move_window, resize_window, wait_for); nothing was sent."),
    }
}

pub(crate) fn uia_text_unavailable(element: &str) -> GateError {
    GateError {
        code: BACKGROUND_UNAVAILABLE,
        message: format!("set_value/type on element \"{element}\" refused: it may take the foreground; nothing was written."),
    }
}

fn target_refusal(verb: &str) -> GateError {
    GateError {
        code: TARGET_REQUIRED,
        message: format!("{verb} refused: needs a locked target window; nothing was sent."),
    }
}

fn background_refusal(verb: &str, why: &str) -> GateError {
    GateError {
        code: BACKGROUND_UNAVAILABLE,
        message: format!("{verb} refused: {why}; nothing was sent."),
    }
}

/// The flags a call carries, and whether it named a target. The flags
/// survive in the schema so old callers get a typed refusal instead of an
/// "unexpected keyword" error — but no flag buys an injection: `decide`
/// never consults them for delivery.
#[derive(Clone, Copy, Debug)]
pub struct Gate {
    pub has_target: bool,
    pub allow_foreground: bool,
    pub allow_cursor: bool,
    /// Retained for schema compatibility; `clipboard_set` is refused whether
    /// or not it is set.
    pub allow_clipboard: bool,
    /// True only for `desktop:"hidden"`: a private desktop the server created
    /// for one launched program. Posted keyboard to the hidden desktop stays
    /// available (no owner session to desync there); the owner's desktop is
    /// posted-to only with a locked target.
    pub private_desktop: bool,
}

impl Gate {
    pub fn new(has_target: bool, allow_foreground: bool, allow_cursor: bool) -> Self {
        Gate {
            has_target,
            allow_foreground,
            allow_cursor,
            allow_clipboard: false,
            private_desktop: false,
        }
    }

    /// Retained for schema compatibility; no flag buys a clipboard write.
    pub fn allow_clipboard(mut self, allow: bool) -> Self {
        self.allow_clipboard = allow;
        self
    }

    /// Mark this call as driving a PRIVATE desktop (the server's own hidden
    /// desktop), where posted keyboard to the launched program stays
    /// available.
    pub fn private_desktop(mut self, private: bool) -> Self {
        self.private_desktop = private;
        self
    }

    /// Decide the delivery path for one action, or refuse before acting.
    /// Background-only: delivery is posted/UIA to a locked target, or a
    /// typed refusal. There is no foreground/input path to unlock.
    ///
    /// `has_coords`: x/y supplied. `has_element`: an element selector
    /// supplied.
    pub fn decide(
        &self,
        verb: &str,
        has_coords: bool,
        has_element: bool,
    ) -> Result<Delivery, GateError> {
        match verb {
            "move_window" | "resize_window" => {
                if self.has_target {
                    Ok(Delivery::Posted)
                } else {
                    Err(target_refusal(verb))
                }
            }
            "click" => {
                if has_element {
                    if self.has_target {
                        Ok(Delivery::Uia)
                    } else {
                        Err(target_refusal("click on an element"))
                    }
                } else if has_coords {
                    if self.has_target {
                        Ok(Delivery::Posted)
                    } else {
                        Err(no_cursor_policy("click x/y"))
                    }
                } else if self.has_target {
                    Err(background_refusal(
                        "click",
                        "a posted click needs exact client x/y (or an element)",
                    ))
                } else {
                    Err(no_cursor_policy("click"))
                }
            }
            "type" | "key" => {
                if verb == "type" && has_element {
                    return Err(background_refusal(
                        "type on an element",
                        "use set_value or plain type on the locked window",
                    ));
                }
                if self.has_target {
                    return Ok(Delivery::Posted);
                }
                Err(target_refusal(verb))
            }
            "invoke" => {
                if !self.has_target {
                    return Err(target_refusal(verb));
                }
                Ok(Delivery::Uia)
            }
            "set_value" => {
                if !self.has_target {
                    return Err(target_refusal(verb));
                }
                Err(background_refusal(
                    "set_value",
                    "UIA ValuePattern.SetValue may focus the control",
                ))
            }
            "wait_for" => Ok(Delivery::None),
            "down" | "up" | "drag" | "scroll" | "hotkey" | "focus_window" | "clipboard_set"
            | "clipboard_get" | "wait" => Err(unsupported_verb(verb)),
            _ => Err(unsupported_verb(verb)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(has_target: bool, fg: bool, cur: bool) -> Gate {
        Gate::new(has_target, fg, cur)
    }

    fn code(r: Result<Delivery, GateError>) -> Option<&'static str> {
        r.err().map(|e| e.code)
    }

    #[test]
    fn default_gate_refuses_every_injecting_verb() {
        let gate = g(false, false, false);
        for verb in ["move_window", "resize_window"] {
            assert_eq!(
                code(gate.decide(verb, true, false)),
                Some(TARGET_REQUIRED),
                "{verb} without a target"
            );
        }
        assert_eq!(
            code(gate.decide("click", true, false)),
            Some(NO_CURSOR_POLICY)
        );
        assert_eq!(
            code(gate.decide("click", false, false)),
            Some(NO_CURSOR_POLICY)
        );
        for verb in [
            "down",
            "up",
            "drag",
            "scroll",
            "hotkey",
            "focus_window",
            "wait",
            "clipboard_get",
        ] {
            assert_eq!(
                code(gate.decide(verb, false, false)),
                Some(UNSUPPORTED_VERB),
                "{verb} is not a lite verb"
            );
        }
        assert_eq!(
            code(gate.decide("scroll", true, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(gate.decide("type", false, false)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(
            code(gate.decide("key", false, false)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(
            code(gate.decide("invoke", false, true)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(
            code(gate.decide("set_value", false, true)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(
            code(gate.decide("click", false, true)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(gate.decide("wait_for", false, false), Ok(Delivery::None));
        assert_eq!(
            code(gate.decide("clipboard_set", false, false)),
            Some(UNSUPPORTED_VERB)
        );
    }

    #[test]
    fn clipboard_write_is_always_refused() {
        let e = g(false, false, false)
            .decide("clipboard_set", false, false)
            .unwrap_err();
        assert_eq!(e.code, UNSUPPORTED_VERB);
        assert!(
            e.text().contains("not a lite verb"),
            "refusal must name the rule: {}",
            e.text()
        );
        assert!(
            e.text().starts_with(UNSUPPORTED_VERB) && e.text().contains("nothing was sent."),
            "refusal must be typed and state nothing changed: {}",
            e.text()
        );
        for gate in [g(false, true, true), g(true, true, true)] {
            assert_eq!(
                code(gate.decide("clipboard_set", false, false)),
                Some(UNSUPPORTED_VERB),
                "no flag authorises a clipboard write"
            );
        }
    }

    #[test]
    fn flags_buy_nothing_no_foreground_path_exists() {
        for gate in [g(false, true, false), g(false, true, true)] {
            assert_eq!(
                code(gate.decide("type", false, false)),
                Some(TARGET_REQUIRED)
            );
            assert_eq!(
                code(gate.decide("key", false, false)),
                Some(TARGET_REQUIRED)
            );
            assert_eq!(
                code(gate.decide("hotkey", false, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("down", false, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("click", false, false)),
                Some(NO_CURSOR_POLICY)
            );
            assert_eq!(
                code(gate.decide("focus_window", false, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("move_window", true, false)),
                Some(TARGET_REQUIRED)
            );
            assert_eq!(
                code(gate.decide("move", true, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("resize", true, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("click", true, false)),
                Some(NO_CURSOR_POLICY)
            );
            assert_eq!(
                code(gate.decide("drag", false, false)),
                Some(UNSUPPORTED_VERB)
            );
            assert_eq!(
                code(gate.decide("scroll", true, false)),
                Some(UNSUPPORTED_VERB)
            );
        }
        let gate = g(true, true, true);
        assert_eq!(gate.decide("type", false, false), Ok(Delivery::Posted));
        assert_eq!(gate.decide("key", false, false), Ok(Delivery::Posted));
        assert_eq!(
            code(gate.decide("hotkey", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(gate.decide("click", true, false), Ok(Delivery::Posted));
        assert_eq!(
            code(gate.decide("drag", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(gate.decide("click", false, true), Ok(Delivery::Uia));
        assert_eq!(
            code(gate.decide("move", true, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(gate.decide("resize", true, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            gate.decide("move_window", true, false),
            Ok(Delivery::Posted)
        );
        assert_eq!(
            code(gate.decide("focus_window", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(gate.decide("clipboard_set", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(gate.decide("set_value", false, true)),
            Some(BACKGROUND_UNAVAILABLE)
        );
    }

    #[test]
    fn pointer_verbs_refuse_with_no_cursor_policy() {
        let cursor_only = g(false, false, true);
        assert_eq!(
            code(cursor_only.decide("move_window", true, false)),
            Some(TARGET_REQUIRED)
        );
        assert_eq!(
            code(cursor_only.decide("move", true, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(cursor_only.decide("click", true, false)),
            Some(NO_CURSOR_POLICY)
        );
        assert_eq!(
            code(cursor_only.decide("drag", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(cursor_only.decide("scroll", true, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(cursor_only.decide("type", false, false)),
            Some(TARGET_REQUIRED)
        );
        let both = g(false, true, true);
        assert_eq!(
            both.decide("move_window", true, false).unwrap_err().code,
            TARGET_REQUIRED
        );
        assert_eq!(
            code(both.decide("click", true, false)),
            Some(NO_CURSOR_POLICY)
        );
        assert_eq!(
            code(both.decide("drag", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        assert_eq!(
            code(both.decide("scroll", true, false)),
            Some(UNSUPPORTED_VERB)
        );
    }

    #[test]
    fn a_target_switches_to_uia_and_posted_delivery_without_flags() {
        let gate = g(true, false, false);
        assert_eq!(gate.decide("click", true, false), Ok(Delivery::Posted));
        assert_eq!(gate.decide("click", false, true), Ok(Delivery::Uia));
        for verb in ["down", "up", "drag", "scroll"] {
            assert_eq!(
                code(gate.decide(verb, true, false)),
                Some(UNSUPPORTED_VERB),
                "{verb} is not a lite verb"
            );
        }
        assert_eq!(
            code(gate.decide("type", false, true)),
            Some(BACKGROUND_UNAVAILABLE)
        );
        for verb in ["type", "key"] {
            assert_eq!(
                gate.decide(verb, false, false),
                Ok(Delivery::Posted),
                "{verb} posts to a locked target"
            );
            let e = g(false, false, false)
                .decide(verb, false, false)
                .unwrap_err();
            assert_eq!(e.code, TARGET_REQUIRED, "{verb}");
        }
        assert_eq!(
            code(gate.decide("hotkey", false, false)),
            Some(UNSUPPORTED_VERB)
        );
        let private = g(true, false, false).private_desktop(true);
        assert_eq!(private.decide("type", false, false), Ok(Delivery::Posted));
        assert_eq!(private.decide("key", false, false), Ok(Delivery::Posted));
        assert_eq!(gate.decide("invoke", false, true), Ok(Delivery::Uia));
        assert_eq!(
            code(gate.decide("set_value", false, true)),
            Some(BACKGROUND_UNAVAILABLE)
        );
        assert_eq!(
            gate.decide("move_window", true, false),
            Ok(Delivery::Posted)
        );
        assert_eq!(
            gate.decide("resize_window", true, false),
            Ok(Delivery::Posted)
        );
        let e = gate.decide("click", false, false).unwrap_err();
        assert_eq!(e.code, BACKGROUND_UNAVAILABLE);
        assert!(e.text().contains("needs exact client x/y"), "{}", e.text());
    }

    #[test]
    fn no_permits_no_injection_apis() {
        let gate = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/gate.rs"))
            .expect("gate.rs readable");
        let prod = gate.split("#[cfg(test)]").next().unwrap_or("");
        for sym in [
            concat!("Send", "Input("),
            concat!("Set", "CursorPos("),
            concat!("Set", "ForegroundWindow("),
            concat!("Bring", "WindowToTop("),
            concat!("mouse", "_event("),
            "ForegroundPermit",
            "CursorPermit",
            "ClipboardPermit",
        ] {
            assert!(
                !prod.contains(sym),
                "gate.rs must not mention {sym}: the escalation path is deleted"
            );
        }
    }

    #[test]
    fn refusals_name_the_recovery_in_every_code() {
        for (gate, verb) in [
            (g(false, false, false), "type"),
            (g(false, false, false), "move"),
            (g(false, false, false), "invoke"),
            (g(false, false, false), "drag"),
        ] {
            let e = gate.decide(verb, true, false).unwrap_err();
            let t = e.text();
            assert!(
                t.starts_with(e.code),
                "refusal text must start with its code: {t}"
            );
            assert!(
                t.contains("nothing was sent.") || t.contains("nothing was written."),
                "refusal must state no input: {t}"
            );
        }
        for verb in ["focus_window", "clipboard_set"] {
            let e = g(false, false, false)
                .decide(verb, true, false)
                .unwrap_err();
            assert!(
                e.text().contains("not a lite verb"),
                "{verb} must name the rule: {}",
                e.text()
            );
            assert!(
                !e.text().contains("allow_foreground:true")
                    && !e.text().contains("allow_cursor:true")
                    && !e.text().contains("allow_clipboard:true"),
                "{verb} must not beg for a flag: {}",
                e.text()
            );
        }
    }
}
