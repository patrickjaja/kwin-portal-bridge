//! Listening threads: the session bus (messages of the loaded KWin script,
//! kglobalaccel key presses, KWin restarts) and the screen lock. For a paste the
//! lock is not taken from these messages, which can wait in a queue, but asked
//! for at that moment ([`lock_now`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use dbus::Message;
use dbus::arg::{PropMap, RefArg};
use dbus::blocking::Connection;
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;

use super::hold_keys::{self, Edge};
use super::proto::{Role, SwallowKey};
use super::swallow;
use super::windows::ActiveMsg;
use crate::abort_watch::{COMPONENT_IFACE, KGA_NAME, add_match, call, connect_bounded};
use crate::kwin::BRIDGE_INTERFACE;

const POLL: Duration = Duration::from_millis(200);
const KWIN: &str = "org.kde.KWin";
const DBUS: &str = "org.freedesktop.DBus";
const LOGIN: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
const SESSION_IFACE: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// Served by KWin's own lock screen.
const SAVER: &str = "org.freedesktop.ScreenSaver";
const SAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
/// One look at the lock, each of the two sources.
const LOCK_LIMIT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    Unlocked,
    Locked,
    /// Nobody answered: for a paste as good as locked.
    Unknown,
}

/// Is the screen locked right now? Both sources are asked: the session that
/// logind names can be the wrong one.
pub fn lock_now() -> Lock {
    let ask = |f: fn() -> Result<bool>| {
        std::thread::spawn(move || {
            super::with_deadline(LOCK_LIMIT, move || {
                f().inspect_err(|e| super::log(format!("screen lock: {e:#}")))
                    .ok()
            })
        })
    };
    let (logind, saver) = (ask(logind_locked), ask(saver_locked));
    judge(logind.join().unwrap_or(None), saver.join().unwrap_or(None))
}

fn judge(logind: Option<bool>, saver: Option<bool>) -> Lock {
    match (logind, saver) {
        (Some(true), _) | (_, Some(true)) => Lock::Locked,
        (None, None) => Lock::Unknown,
        _ => Lock::Unlocked,
    }
}

fn logind_locked() -> Result<bool> {
    let conn = Connection::new_system()?;
    locked_hint(&conn, &own_session(&conn)?)
}

fn saver_locked() -> Result<bool> {
    let conn = connect_bounded().map_err(|e| anyhow!("{e}"))?;
    let r = call(&conn, SAVER, SAVER_PATH, SAVER, "GetActive", |m| m)
        .map_err(|e| anyhow!("GetActive: {}", e.message().unwrap_or("failed")))?;
    Ok(r.read1::<bool>()?)
}

#[derive(Debug, Clone, PartialEq)]
pub enum BusMsg {
    Active(ActiveMsg),
    /// The card's window appeared.
    Mapped,
    ScriptError(String),
    Swallowed(SwallowKey, bool),
    /// A hold key that kglobalaccel took for Quick write.
    Hold(Role, Edge),
    /// KWin has a new owner: the script is gone.
    KWinRestarted,
    /// kglobalaccel came (`true`) or went: the key shortcuts are gone.
    Keys(bool),
    Locked(bool),
    /// The session bus is gone.
    Lost,
}

type Sink = Arc<dyn Fn(BusMsg) + Send + Sync>;

/// Ends the threads when dropped.
pub struct Listener {
    stop: Arc<AtomicBool>,
    /// Bus name the KWin script sends to.
    pub name: String,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn run(
    conn: Connection,
    stop: Arc<AtomicBool>,
    name: &str,
    lost: impl FnOnce() + Send + 'static,
) -> Result<()> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if conn.process(POLL).is_err() {
                    lost();
                    return;
                }
            }
        })?;
    Ok(())
}

/// A message of the loaded script: one JSON string argument.
fn script_msg(member: &str, arg: &str) -> Option<BusMsg> {
    match member {
        "active" => serde_json::from_str(arg).ok().map(BusMsg::Active),
        "mapped" => Some(BusMsg::Mapped),
        "error" => Some(BusMsg::ScriptError(arg.to_owned())),
        _ => None,
    }
}

pub fn listen(app_id: &str, sink: Sink) -> Result<Listener> {
    let boxed = |e: Box<dyn std::error::Error + Send + Sync>| anyhow!("{e}");
    let conn = connect_bounded().map_err(boxed)?;
    let name = conn.unique_name().to_string();

    let tx = sink.clone();
    conn.start_receive(
        MatchRule::new_method_call().with_interface(BRIDGE_INTERFACE),
        Box::new(move |msg: Message, _| {
            if let (Some(member), Some(arg)) = (msg.member(), msg.get1::<String>())
                && let Some(m) = script_msg(&member, &arg)
            {
                tx(m);
            }
            true
        }),
    );

    let component = swallow::component(app_id);
    let holds = hold_keys::component(app_id);
    for (signal, edge) in [
        ("globalShortcutPressed", Edge::Down),
        ("globalShortcutRepeated", Edge::Repeat),
        ("globalShortcutReleased", Edge::Up),
    ] {
        let rule = MatchRule::new_signal(COMPONENT_IFACE, signal);
        for c in [&component, &holds] {
            add_match(&conn, &format!("{},arg0='{c}'", rule.match_str())).map_err(boxed)?;
        }
        let (tx, component, holds) = (sink.clone(), component.clone(), holds.clone());
        conn.start_receive(
            rule,
            Box::new(move |msg, _| {
                let Ok((c, action)) = msg.read2::<String, String>() else {
                    return true;
                };
                if c == holds
                    && let Some(role) = hold_keys::role_of(&action)
                {
                    tx(BusMsg::Hold(role, edge));
                } else if c == component
                    && edge != Edge::Repeat
                    && let Some(key) = swallow::key_of(&action)
                {
                    tx(BusMsg::Swallowed(key, edge == Edge::Down));
                }
                true
            }),
        );
    }

    let rule = MatchRule::new_signal(DBUS, "NameOwnerChanged").with_sender(DBUS);
    for watched in [KWIN, KGA_NAME] {
        add_match(&conn, &format!("{},arg0='{watched}'", rule.match_str())).map_err(boxed)?;
    }
    let tx = sink.clone();
    conn.start_receive(
        rule,
        Box::new(move |msg, _| {
            if let Ok((name, _, new)) = msg.read3::<String, String, String>() {
                match name.as_str() {
                    KWIN if !new.is_empty() => tx(BusMsg::KWinRestarted),
                    KGA_NAME => tx(BusMsg::Keys(!new.is_empty())),
                    _ => {}
                }
            }
            true
        }),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let lost = sink.clone();
    run(conn, stop.clone(), "session-bus", move || {
        lost(BusMsg::Lost);
    })?;
    if let Err(e) = watch_logind(sink.clone(), stop.clone()) {
        super::log(format!("screen lock: {e:#}"));
        if let Err(e) = watch_saver(sink, stop.clone()) {
            super::log(format!("screen lock: {e:#}"));
        }
    }
    Ok(Listener { stop, name })
}

/// logind's `LockedHint` of this session: once now, then on every change.
fn watch_logind(sink: Sink, stop: Arc<AtomicBool>) -> Result<()> {
    let conn = Connection::new_system()?;
    let path = own_session(&conn)?;
    let rule = MatchRule::new_signal(PROPERTIES, "PropertiesChanged");
    let filter = format!(
        "{},sender='{LOGIN}',path='{path}',arg0='{SESSION_IFACE}'",
        rule.match_str()
    );
    add_match(&conn, &filter).map_err(|e| anyhow!("{e}"))?;
    sink(BusMsg::Locked(locked_hint(&conn, &path)?));
    conn.start_receive(
        rule,
        Box::new(move |msg, _| {
            if msg.path().is_some_and(|p| p == path)
                && let Ok((_, changed)) = msg.read2::<String, PropMap>()
                && let Some(v) = changed.get("LockedHint")
            {
                sink(BusMsg::Locked(is_true(&v.0)));
            }
            true
        }),
    );
    run(conn, stop, "system-bus", || {
        super::log("screen lock: the system bus is gone");
    })
}

/// The same from the lock screen itself, where logind does not know this
/// session.
fn watch_saver(sink: Sink, stop: Arc<AtomicBool>) -> Result<()> {
    let conn = connect_bounded().map_err(|e| anyhow!("{e}"))?;
    let rule = MatchRule::new_signal(SAVER, "ActiveChanged").with_path(SAVER_PATH);
    add_match(&conn, &rule.match_str()).map_err(|e| anyhow!("{e}"))?;
    sink(BusMsg::Locked(saver_locked()?));
    conn.start_receive(
        rule,
        Box::new(move |msg, _| {
            if let Some(locked) = msg.get1::<bool>() {
                sink(BusMsg::Locked(locked));
            }
            true
        }),
    );
    // The session bus has a listener that ends the program with it.
    run(conn, stop, "screen-lock", || {})
}

fn locked_hint(conn: &Connection, path: &str) -> Result<bool> {
    let v = property(conn, path, "LockedHint")?;
    // Anything but a boolean is no answer.
    v.as_i64()
        .map(|n| n != 0)
        .ok_or_else(|| anyhow!("LockedHint is no boolean"))
}

/// The logind object of the session this process belongs to.
fn own_session(conn: &Connection) -> Result<dbus::Path<'static>> {
    // The app runs in the user's service manager, which belongs to no session:
    // the environment names it, `auto` is logind's best guess.
    let named = std::env::var("XDG_SESSION_ID").ok();
    let asked = named
        .and_then(|id| session_path(conn, &id))
        .unwrap_or_else(|| dbus::Path::from("/org/freedesktop/login1/session/auto"));
    // Signals come from the session's own path, never from `auto`.
    let id = property(conn, &asked, "Id")?;
    id.as_str()
        .and_then(|id| session_path(conn, id))
        .ok_or_else(|| anyhow!("no session"))
}

fn is_true(v: &dyn RefArg) -> bool {
    v.as_i64() == Some(1) || v.as_u64() == Some(1)
}

fn session_path(conn: &Connection, id: &str) -> Option<dbus::Path<'static>> {
    let r = call(conn, LOGIN, LOGIN_PATH, MANAGER_IFACE, "GetSession", |m| {
        m.append1(id)
    });
    Some(r.ok()?.read1::<dbus::Path>().ok()?.into_static())
}

fn property(conn: &Connection, path: &str, name: &str) -> Result<Box<dyn RefArg>> {
    let r = call(conn, LOGIN, path, PROPERTIES, "Get", |m| {
        m.append2(SESSION_IFACE, name)
    })
    .map_err(|e| anyhow!("{name}: {}", e.message().unwrap_or("failed")))?;
    Ok(r.read1::<dbus::arg::Variant<Box<dyn RefArg>>>()?.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_messages() {
        assert_eq!(
            script_msg("active", r#"{"id":"{a}","hud":false}"#),
            Some(BusMsg::Active(ActiveMsg {
                id: "{a}".into(),
                hud: false
            }))
        );
        assert_eq!(script_msg("mapped", "{}"), Some(BusMsg::Mapped));
        assert_eq!(script_msg("active", "nope"), None);
        assert_eq!(script_msg("other", "{}"), None);
    }

    #[test]
    fn an_unknown_lock_is_not_an_open_screen() {
        assert_eq!(judge(None, None), Lock::Unknown);
        assert_eq!(judge(Some(false), None), Lock::Unlocked);
        assert_eq!(judge(None, Some(false)), Lock::Unlocked);
        // logind can answer for another session.
        assert_eq!(judge(Some(false), Some(true)), Lock::Locked);
        assert_eq!(judge(Some(true), Some(false)), Lock::Locked);
        assert_eq!(judge(None, Some(true)), Lock::Locked);
    }

    #[test]
    fn booleans() {
        assert!(is_true(&true) && !is_true(&false));
    }
}
