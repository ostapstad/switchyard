// Wire protocol: host→extension frames (start/event/screen/reply/stop) and the
// extension→host frames this task emits (finish, action-failure). Payload fields are
// siblings of "type"; reading is tolerant (unknown keys ignored, missing keys defaulted).
use serde_json::Value;

#[derive(Debug)]
pub enum HostFrame {
    Start(StartFrame),
    Stop { reason: String },
    /// Host opened a screen for a view command: {"type":"screen","token":UUID,"id"?}.
    Screen { token: String, id: Option<String> },
    /// Host event: {revision, input, screenToken?, actionToken?, retainedPageGeneration?}.
    Event {
        revision: u64,
        input: Value,
        screen_token: Option<String>,
    },
    Other { ty: String },
}

#[derive(Debug, Default)]
pub struct StartFrame {
    pub command: String,
    pub arguments: Value,
    pub preferences: Value,
    pub data_folder: Option<String>,
    /// Host run reason (spec §3.1): user | menu-opened | schedule | widget |
    /// launch | command. Empty when absent.
    pub reason: String,
    /// Menu-bar runs only: when the menu-bar UI last rendered successfully.
    pub menu_bar_last_success: Option<String>,
}

/// Try each candidate key in order (the exact start-field list is a known [gap]).
fn get<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().filter_map(|k| v.get(*k)).find(|v| !v.is_null())
}

fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    get(v, keys).and_then(|x| x.as_str()).map(str::to_owned)
}

impl HostFrame {
    /// Parse one frame's JSON. Unknown types are tolerated as `Other`.
    pub fn parse(body: &[u8]) -> Result<HostFrame, String> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("bad JSON: {e}"))?;
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
        match ty.as_str() {
            "start" => {
                let arg_keys = ["arguments", "args", "invocationArguments"];
                let pref_keys = ["preferences", "prefs"];
                Ok(HostFrame::Start(StartFrame {
                    command: str_field(&v, &["command", "commandId", "command_id"]).unwrap_or_default(),
                    arguments: v.get(arg_keys[0]).or_else(|| get(&v, &arg_keys)).cloned().unwrap_or(Value::Null),
                    preferences: get(&v, &pref_keys).cloned().unwrap_or(Value::Null),
                    data_folder: str_field(&v, &["dataFolder", "data_folder", "dataDir"]),
                    reason: str_field(&v, &["reason"]).unwrap_or_default(),
                    menu_bar_last_success: str_field(&v, &["menuBarLastSuccess", "menu_bar_last_success"]),
                }))
            }
            "stop" => Ok(HostFrame::Stop {
                reason: str_field(&v, &["reason"]).unwrap_or_default(),
            }),
            "screen" => Ok(HostFrame::Screen {
                // The key is "token"; "screenToken" tolerated for lenience.
                token: str_field(&v, &["token", "screenToken"]).unwrap_or_default(),
                id: str_field(&v, &["id"]),
            }),
            "event" => Ok(HostFrame::Event {
                revision: v.get("revision").and_then(Value::as_u64).unwrap_or(0),
                input: v.get("input").cloned().unwrap_or(Value::Null),
                screen_token: str_field(&v, &["screenToken", "screen_token"]),
            }),
            _ => Ok(HostFrame::Other { ty }),
        }
    }
}

impl StartFrame {
    /// Command arguments as key/value pairs (object, or an array of {name, value}).
    pub fn arg(&self, key: &str) -> Option<String> {
        match &self.arguments {
            Value::Object(m) => m.get(key).and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            }),
            Value::Array(items) => items.iter().find_map(|it| {
                if it.get("name").and_then(Value::as_str) == Some(key) {
                    it.get("value").and_then(Value::as_str).map(str::to_owned)
                } else {
                    None
                }
            }),
            _ => None,
        }
    }
}

/// The Action.id carried by an event input. Spec §14: the `action` input identifies the
/// triggered action and its `id` matches `Action.id`; leniently also accepts the id under
/// an `action` key (the field name submit/preview-action/right-click inputs use).
pub fn action_id(input: &Value) -> Option<String> {
    get(input, &["id", "action"]).and_then(Value::as_str).map(str::to_owned)
}

/// Extension→host frames. `finish` ends the run (optional HUD text); `render`/`page` push
/// view UI to the host's screen; `action-failure` reports a failed host-side action.
pub enum ExtFrame {
    Finish { hud: Option<String> },
    /// Render UI onto the screen: {"type":"render","revision":Int,"ui":<UI>,"screenToken"?}.
    /// The host keeps only strictly-rising revisions with a matching screenToken.
    Render {
        revision: u64,
        ui: Value,
        screen_token: Option<String>,
    },
    /// Page reply: {"type":"page","request":<PageRequest>,"screenToken"?,"page"?:{ui,nextCursor?}}.
    /// Absent `page` = failed/empty page (host retries).
    Page {
        request: Value,
        screen_token: Option<String>,
        page: Option<Value>,
    },
    /// Fire-and-forget host call (spec §15): {"type":"request","id":N,"call":{…}}.
    /// `call` is a tagged object ({"type":"copy","text":…}, {"type":"hud","text":…},
    /// {"type":"openSettings"}). The host answers with a `reply` frame, which parses
    /// as `HostFrame::Other`; ids are unique per session (the consumer's job).
    Request { id: u64, call: Value },
    #[allow(dead_code)]
    ActionFailure,
}

impl ExtFrame {
    pub fn to_json(&self) -> Value {
        match self {
            ExtFrame::Finish { hud } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::from("finish"));
                if let Some(h) = hud {
                    m.insert("hud".into(), Value::from(h.clone()));
                }
                Value::Object(m)
            }
            ExtFrame::Render { revision, ui, screen_token } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::from("render"));
                m.insert("revision".into(), Value::from(*revision));
                m.insert("ui".into(), ui.clone());
                if let Some(t) = screen_token {
                    m.insert("screenToken".into(), Value::from(t.clone()));
                }
                Value::Object(m)
            }
            ExtFrame::Page { request, screen_token, page } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::from("page"));
                m.insert("request".into(), request.clone());
                if let Some(t) = screen_token {
                    m.insert("screenToken".into(), Value::from(t.clone()));
                }
                if let Some(p) = page {
                    m.insert("page".into(), p.clone());
                }
                Value::Object(m)
            }
            ExtFrame::Request { id, call } => {
                serde_json::json!({"type": "request", "id": id, "call": call})
            }
            ExtFrame::ActionFailure => {
                serde_json::json!({"type": "action-failure"})
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_parses_pinned_fields() {
        let body = br#"{"type":"start","command":"preheat-named",
            "arguments":{"model":"Big-128K","context":"64k"},
            "preferences":{"proxy-url":"http://127.0.0.1:11434/"},
            "dataFolder":"/tmp/data","api":"1.0","locale":"en"}"#;
        match HostFrame::parse(body).unwrap() {
            HostFrame::Start(s) => {
                assert_eq!(s.command, "preheat-named");
                assert_eq!(s.arg("model").as_deref(), Some("Big-128K"));
                assert_eq!(s.arg("context").as_deref(), Some("64k"));
                assert_eq!(s.data_folder.as_deref(), Some("/tmp/data"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn start_with_array_arguments_and_missing_fields() {
        let body = br#"{"type":"start","arguments":[{"name":"model","value":"qwen"}]}"#;
        match HostFrame::parse(body).unwrap() {
            HostFrame::Start(s) => {
                assert_eq!(s.command, "");
                assert_eq!(s.arg("model").as_deref(), Some("qwen"));
                assert!(s.data_folder.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn stop_and_unknown_types() {
        assert!(matches!(
            HostFrame::parse(br#"{"type":"stop","reason":"time-limit"}"#).unwrap(),
            HostFrame::Stop { .. }
        ));
        assert!(matches!(
            HostFrame::parse(br#"{"type":"reply","id":3}"#).unwrap(),
            HostFrame::Other { ty } if ty == "reply"
        ));
        assert!(HostFrame::parse(b"not json").is_err());
    }

    #[test]
    fn screen_parses_token_and_id() {
        match HostFrame::parse(br#"{"type":"screen","token":"9A1E","id":"settings"}"#).unwrap() {
            HostFrame::Screen { token, id } => {
                assert_eq!(token, "9A1E");
                assert_eq!(id.as_deref(), Some("settings"));
            }
            other => panic!("{other:?}"),
        }
        // The id is optional; a bare token still parses.
        match HostFrame::parse(br#"{"type":"screen","token":"9A1E"}"#).unwrap() {
            HostFrame::Screen { token, id } => {
                assert_eq!(token, "9A1E");
                assert_eq!(id, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn event_parses_leniently() {
        match HostFrame::parse(
            br#"{"type":"event","revision":2,"input":{"type":"action","id":"preheat"},
                "screenToken":"9A1E","actionToken":"t1"}"#,
        ).unwrap() {
            HostFrame::Event { revision, input, screen_token } => {
                assert_eq!(revision, 2);
                assert_eq!(input.get("id").and_then(Value::as_str), Some("preheat"));
                assert_eq!(screen_token.as_deref(), Some("9A1E"));
            }
            other => panic!("{other:?}"),
        }
        // Missing revision/input default; screenToken absent.
        match HostFrame::parse(br#"{"type":"event"}"#).unwrap() {
            HostFrame::Event { revision, input, screen_token } => {
                assert_eq!(revision, 0);
                assert_eq!(input, Value::Null);
                assert_eq!(screen_token, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn action_id_reads_the_action_input() {
        let id = |input: Value| action_id(&input);
        assert_eq!(id(serde_json::json!({"type":"action","id":"eject"})).as_deref(), Some("eject"));
        // Lenient: the `action` key (submit/preview-action/right-click inputs) also works.
        assert_eq!(id(serde_json::json!({"type":"submit","action":"save"})).as_deref(), Some("save"));
        // Non-action inputs carry no Action.id.
        assert_eq!(id(serde_json::json!({"type":"search","text":"q"})), None);
    }

    #[test]
    fn render_and_page_frames_are_flat_envelopes() {
        let ui = serde_json::json!({"type":"list","sections":[]});
        assert_eq!(
            ExtFrame::Render { revision: 3, ui: ui.clone(), screen_token: None }.to_json(),
            serde_json::json!({"type":"render","revision":3,"ui":ui})
        );
        assert_eq!(
            ExtFrame::Render { revision: 1, ui, screen_token: Some("9A1E".into()) }.to_json(),
            serde_json::json!({"type":"render","revision":1,"ui":{"type":"list","sections":[]},"screenToken":"9A1E"})
        );
        // Absent page = failed/empty page: the "page" key is omitted entirely.
        assert_eq!(
            ExtFrame::Page {
                request: serde_json::json!({"query":null,"cursor":null}),
                screen_token: None,
                page: None,
            }.to_json(),
            serde_json::json!({"type":"page","request":{"query":null,"cursor":null}})
        );
        assert_eq!(
            ExtFrame::Page {
                request: serde_json::json!({"query":"q"}),
                screen_token: Some("9A1E".into()),
                page: Some(serde_json::json!({"ui":{"type":"list","sections":[]},"nextCursor":"c2"})),
            }.to_json(),
            serde_json::json!({"type":"page","request":{"query":"q"},"screenToken":"9A1E",
                "page":{"ui":{"type":"list","sections":[]},"nextCursor":"c2"}})
        );
    }

    #[test]
    fn finish_omits_absent_hud() {
        assert_eq!(
            ExtFrame::Finish { hud: None }.to_json(),
            serde_json::json!({"type": "finish"})
        );
        assert_eq!(
            ExtFrame::Finish { hud: Some("hi".into()) }.to_json(),
            serde_json::json!({"type": "finish", "hud": "hi"})
        );
        assert_eq!(
            ExtFrame::ActionFailure.to_json(),
            serde_json::json!({"type": "action-failure"})
        );
    }

    #[test]
    fn start_parses_reason_and_menu_bar_last_success() {
        match HostFrame::parse(
            br#"{"type":"start","command":"menu-bar","reason":"menu-opened",
                 "menuBarLastSuccess":"2026-12-25T00:00:00Z"}"#,
        ).unwrap() {
            HostFrame::Start(s) => {
                assert_eq!(s.reason, "menu-opened");
                assert_eq!(s.menu_bar_last_success.as_deref(), Some("2026-12-25T00:00:00Z"));
            }
            other => panic!("{other:?}"),
        }
        // Absent → defaults (empty reason, no last-success).
        match HostFrame::parse(br#"{"type":"start","command":"x"}"#).unwrap() {
            HostFrame::Start(s) => {
                assert_eq!(s.reason, "");
                assert_eq!(s.menu_bar_last_success, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn request_frame_encodes_the_tagged_call() {
        assert_eq!(
            ExtFrame::Request { id: 7, call: serde_json::json!({"type": "copy", "text": "hi"}) }.to_json(),
            serde_json::json!({"type": "request", "id": 7, "call": {"type": "copy", "text": "hi"}})
        );
    }
}
