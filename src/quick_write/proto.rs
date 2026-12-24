//! Quick write line protocol, version 1: one JSON object per line, requests on
//! stdin, events and responses on stdout.
//!
//! Self-contained on purpose (serde and serde_json only, nothing from this
//! crate), so the other bridges can copy it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const PROTO: u32 = 1;

/// The three hold roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Dictate,
    Talk,
    Card,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Dictate => "dictate",
            Role::Talk => "talk",
            Role::Card => "card",
        }
    }
}

/// Keys that can be taken away from the focused application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SwallowKey {
    Escape,
    Return,
    CtrlReturn,
    Tab,
    PageUp,
    PageDown,
}

impl SwallowKey {
    /// The `vk` of a `swallowed` event.
    pub fn vk(self) -> &'static str {
        match self {
            SwallowKey::Escape => "escape",
            SwallowKey::Return => "return",
            SwallowKey::CtrlReturn => "ctrl-return",
            SwallowKey::Tab => "tab",
            SwallowKey::PageUp => "pageup",
            SwallowKey::PageDown => "pagedown",
        }
    }

    /// The keys a `swallow` request names; `page` is both page keys.
    pub fn parse(name: &str) -> Option<&'static [SwallowKey]> {
        Some(match name {
            "escape" => &[SwallowKey::Escape],
            "return" => &[SwallowKey::Return],
            "ctrl-return" => &[SwallowKey::CtrlReturn],
            "tab" => &[SwallowKey::Tab],
            "page" => &[SwallowKey::PageUp, SwallowKey::PageDown],
            "pageup" => &[SwallowKey::PageUp],
            "pagedown" => &[SwallowKey::PageDown],
            _ => return None,
        })
    }
}

/// A step only the user can do. `command`: a shell command that does it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Setup {
    /// Stable name for `setup-run`.
    pub id: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// `setup-run` can do it.
    pub run: bool,
    /// What it unlocks: `keys`, `paste`, `clipboard`, `hud`, `field`.
    pub r#for: Vec<&'static str>,
}

/// Which keys can be hold keys here (`caps.holdKeys`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HoldKeys {
    /// Class of keys -> `shared` (applications still get the key), `alone-taken`
    /// (they get it as a modifier, but not its own press), `taken` (they do not
    /// get it while Quick write is on). A class that is not there cannot be used.
    pub classes: BTreeMap<&'static str, &'static str>,
    /// Keys the desktop side would choose; null: the app names them all.
    pub defaults: Option<Value>,
    /// The desktop asks the user about each change.
    pub confirm: bool,
}

impl HoldKeys {
    pub fn new(classes: &[(&'static str, &'static str)]) -> Self {
        Self {
            classes: classes.iter().copied().collect(),
            defaults: None,
            confirm: false,
        }
    }
}

/// Why a role has no key, for programs (`detail` in the `set-keys` answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// Somebody else has the key.
    Owned,
    /// Its release cannot be told here.
    NoRelease,
    /// Not a hold key, or not on this desktop.
    Unsupported,
    /// Another role has it.
    SameKey,
    /// The keyboard layout has no such key, or more than one.
    NotOnKeyboard,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::Owned => "owned",
            Code::NoRelease => "no-release",
            Code::Unsupported => "unsupported",
            Code::SameKey => "same-key",
            Code::NotOnKeyboard => "not-on-keyboard",
        }
    }
}

/// Why a role has no key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// In plain words.
    pub why: String,
    /// `None`: something that may work next time.
    pub code: Option<Code>,
    /// Who has the key.
    pub owner: Option<String>,
}

impl Refused {
    pub fn new(code: Code, why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            code: Some(code),
            owner: None,
        }
    }

    /// `key` is used by `whose` configuration, in `place`.
    pub fn owned(key: &str, whose: &str, place: &str) -> Self {
        Self {
            why: format!("{key} is already used by your {whose} configuration ({place})"),
            code: Some(Code::Owned),
            owner: Some(format!("{whose}: {place}")),
        }
    }
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self {
            why,
            code: None,
            owner: None,
        }
    }
}

/// `caps` of the `ready` line and of the `recheck` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Caps {
    /// `modifier` | `chord` | `none`.
    pub keys: &'static str,
    pub stray: bool,
    pub swallow: bool,
    pub clipboard: bool,
    /// `managed` | `host` | `none`.
    pub hud: &'static str,
    pub hud_over_fullscreen: bool,
    pub window: bool,
    pub field: bool,
    pub hold_keys: HoldKeys,
    /// Limits that apply on this machine right now, as sentences for users.
    pub notes: Vec<String>,
    /// Steps that are open on this machine right now.
    pub setup: Vec<Setup>,
    /// KDE: can `paste` press the keys? `unknown` (before `activate`) | `ready` | `starting` (the permission is
    /// being asked for or restored) | `denied` | `failed`.
    pub paste: &'static str,
}

/// Lines without an `id`.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Ready {
        desktop: &'static str,
        caps: Caps,
    },
    Unavailable {
        reason: String,
        /// KDE: what the user can do about it.
        setup: Vec<Setup>,
    },
    /// KDE: the capabilities changed after `ready` (the permission dialog was
    /// answered, the user changed a setting): the whole new set.
    Caps(Caps),
    Hold {
        key: Role,
        down: bool,
    },
    Stray,
    Swallowed {
        key: SwallowKey,
        down: bool,
    },
    /// `hwnd` 0: no window has the keyboard. `hud`: it is the HUD's.
    Active {
        hwnd: u64,
        hud: bool,
    },
    /// The session was locked or unlocked. Sent once at the start where the
    /// child can tell at all.
    Locked {
        locked: bool,
    },
    Error {
        msg: String,
    },
}

impl Event {
    pub fn to_value(&self) -> Value {
        match self {
            Event::Ready { desktop, caps } => {
                json!({"ev": "ready", "proto": PROTO, "desktop": desktop, "caps": caps})
            }
            Event::Unavailable { reason, setup } => {
                json!({"ev": "unavailable", "reason": reason, "setup": setup})
            }
            Event::Caps(caps) => json!({"ev": "caps", "caps": caps}),
            Event::Hold { key, down } => json!({"ev": "hold", "key": key.as_str(), "down": down}),
            Event::Stray => json!({"ev": "stray"}),
            Event::Swallowed { key, down } => {
                json!({"ev": "swallowed", "vk": key.vk(), "down": down})
            }
            Event::Active { hwnd, hud: false } => json!({"ev": "active", "hwnd": hwnd}),
            Event::Active { hwnd, hud: true } => {
                json!({"ev": "active", "hwnd": hwnd, "hud": true})
            }
            Event::Locked { locked } => json!({"ev": "locked", "locked": locked}),
            Event::Error { msg } => json!({"ev": "error", "msg": msg}),
        }
    }
}

pub fn response(id: &Value, result: &Result<Value, String>) -> Value {
    match result {
        Ok(v) => json!({"id": id, "ok": true, "result": v}),
        Err(e) => json!({"id": id, "ok": false, "error": e}),
    }
}

/// `{}`: the result of requests that only acknowledge.
pub fn empty() -> Value {
    Value::Object(Map::new())
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct WireRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HudAction {
    Prepare,
    Show,
    Hide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FocusTarget {
    Hud,
}

/// One clipboard format: `text`, or `base64` for binary data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipItem {
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    SetKeys {
        talk: String,
        card: String,
        dictate: String,
    },
    /// `on`: let go of every hold key and taken key, so that the app can record
    /// a new one. Ends with `on: false`, with `set-keys`, or by itself.
    PauseKeys {
        on: bool,
    },
    Swallow {
        keys: Vec<String>,
    },
    SwallowOff,
    Probe,
    Paste {
        hwnd: u64,
    },
    Focus {
        #[serde(default)]
        hwnd: Option<u64>,
        #[serde(default)]
        target: Option<FocusTarget>,
    },
    Hud {
        action: HudAction,
        #[serde(default)]
        owner: Option<u64>,
        #[serde(default)]
        rect: Option<WireRect>,
        /// The card has buttons to click. Needed where the child keeps clicks
        /// away from the card (Hyprland).
        #[serde(default)]
        clicks: bool,
    },
    ClipRead,
    ClipReadText,
    ClipHas {
        format: String,
    },
    ClipWrite {
        items: Vec<ClipItem>,
        #[serde(default)]
        markers: Vec<String>,
    },
    ClipClear,
    ReadWindow {
        hwnd: u64,
        #[serde(default)]
        pid: Option<u32>,
    },
    TrimSelection {
        text: String,
    },
    LastResult {
        text: String,
        #[serde(default)]
        select: bool,
    },
    /// Look again at what stood in the way (`caps.setup`, refused keys).
    Recheck,
    /// Do the open step `step` (an id of `caps.setup`), by a built-in action:
    /// `{"done": bool, "message": "...", "caps": {...}}`. Not named `id`: that
    /// is the request's own.
    SetupRun {
        #[serde(default)]
        step: Option<String>,
    },
    /// The feature is on: do everything that the user could notice.
    /// `{"caps": {...}, "keys": {...}}`.
    Activate,
    /// Undo all of it: `{}`.
    Deactivate,
    Quit,
}

/// One request line. `Err` carries the id (null when the line had none), so
/// a bad request is still answered. The message never quotes the line: it may
/// hold dictated text.
pub fn parse_request(line: &str) -> Result<(Value, Request), (Value, String)> {
    let v: Value =
        serde_json::from_str(line).map_err(|_| (Value::Null, "not a JSON request".to_owned()))?;
    let id = v.get("id").cloned().unwrap_or(Value::Null);
    match serde_json::from_value(v) {
        Ok(req) => Ok((id, req)),
        Err(_) => Err((id, "bad request: unknown op or wrong fields".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse() {
        let ok = |l: &str| parse_request(l).unwrap();
        assert_eq!(
            ok(
                r#"{"id":1,"op":"set-keys","talk":"right-control+right-shift","card":"off","dictate":"right-control"}"#
            ),
            (
                json!(1),
                Request::SetKeys {
                    talk: "right-control+right-shift".into(),
                    card: "off".into(),
                    dictate: "right-control".into(),
                }
            )
        );
        assert_eq!(ok(r#"{"id":2,"op":"swallow-off"}"#).1, Request::SwallowOff);
        assert_eq!(
            ok(r#"{"id":2,"op":"pause-keys","on":true}"#).1,
            Request::PauseKeys { on: true }
        );
        // `keys` is for desktops that ask the user.
        assert_eq!(
            ok(r#"{"id":2,"op":"activate","keys":{"dictate":"f8"}}"#).1,
            Request::Activate
        );
        assert_eq!(ok(r#"{"op":"quit"}"#), (Value::Null, Request::Quit));
        assert_eq!(
            ok(r#"{"id":3,"op":"focus","target":"hud"}"#).1,
            Request::Focus {
                hwnd: None,
                target: Some(FocusTarget::Hud)
            }
        );
        assert_eq!(
            ok(r#"{"id":4,"op":"hud","action":"show","owner":7}"#).1,
            Request::Hud {
                action: HudAction::Show,
                owner: Some(7),
                rect: None,
                clicks: false
            }
        );
        assert_eq!(
            ok(r#"{"id":5,"op":"clip-write","items":[{"mime":"text/plain","text":"a"}],"markers":["ClaudePastedText"]}"#).1,
            Request::ClipWrite {
                items: vec![ClipItem {
                    mime: "text/plain".into(),
                    text: Some("a".into()),
                    base64: None
                }],
                markers: vec!["ClaudePastedText".into()],
            }
        );
        assert_eq!(
            ok(r#"{"id":6,"op":"last-result","text":"x","select":true}"#).1,
            Request::LastResult {
                text: "x".into(),
                select: true
            }
        );
    }

    #[test]
    fn bad_requests_keep_their_id_and_never_echo_text() {
        let (id, e) = parse_request(r#"{"id":9,"op":"nope"}"#).unwrap_err();
        assert_eq!(id, json!(9));
        assert!(e.contains("bad request"), "{e}");
        let (id, e) = parse_request("secret words").unwrap_err();
        assert_eq!(id, Value::Null);
        assert!(!e.contains("secret"), "{e}");
        assert!(parse_request(r#"{"id":1,"op":"paste"}"#).is_err());
        let (_, e) = parse_request(r#"{"id":1,"op":"paste","hwnd":"secret"}"#).unwrap_err();
        assert!(!e.contains("secret"), "{e}");
    }

    #[test]
    fn lines_out() {
        let caps = Caps {
            keys: "modifier",
            stray: true,
            swallow: true,
            clipboard: true,
            hud: "managed",
            hud_over_fullscreen: false,
            window: true,
            field: true,
            hold_keys: HoldKeys::new(&[("right-modifier", "shared"), ("function", "taken")]),
            notes: vec!["A limit.".into()],
            setup: vec![Setup {
                id: "a-step".into(),
                text: "Do this.".into(),
                command: None,
                run: true,
                r#for: vec!["keys"],
            }],
            paste: "starting",
        };
        assert_eq!(
            Event::Ready {
                desktop: "sway",
                caps
            }
            .to_value(),
            json!({"ev":"ready","proto":1,"desktop":"sway","caps":{
                "keys":"modifier","stray":true,"swallow":true,"clipboard":true,
                "hud":"managed","hudOverFullscreen":false,"window":true,"field":true,
                "holdKeys":{"classes":{"right-modifier":"shared","function":"taken"},"defaults":null,"confirm":false},
                "notes":["A limit."],"setup":[{"id":"a-step","text":"Do this.","run":true,"for":["keys"]}],"paste":"starting"}})
        );
        assert_eq!(
            Event::Hold {
                key: Role::Talk,
                down: true
            }
            .to_value(),
            json!({"ev":"hold","key":"talk","down":true})
        );
        assert_eq!(
            Event::Locked { locked: true }.to_value(),
            json!({"ev":"locked","locked":true})
        );
        assert_eq!(Event::Stray.to_value(), json!({"ev":"stray"}));
        assert_eq!(
            Event::Swallowed {
                key: SwallowKey::CtrlReturn,
                down: false
            }
            .to_value(),
            json!({"ev":"swallowed","vk":"ctrl-return","down":false})
        );
        assert_eq!(
            Event::Active {
                hwnd: 6,
                hud: false
            }
            .to_value(),
            json!({"ev":"active","hwnd":6})
        );
        assert_eq!(
            response(&json!(4), &Ok(empty())),
            json!({"id":4,"ok":true,"result":{}})
        );
        assert_eq!(
            response(&json!(4), &Err("x".into())),
            json!({"id":4,"ok":false,"error":"x"})
        );
    }

    #[test]
    fn swallow_names() {
        assert_eq!(
            SwallowKey::parse("page"),
            Some(&[SwallowKey::PageUp, SwallowKey::PageDown][..])
        );
        for k in ["escape", "return", "ctrl-return", "tab"] {
            assert_eq!(SwallowKey::parse(k).unwrap()[0].vk(), k);
        }
        assert_eq!(SwallowKey::parse("f1"), None);
    }
}
