//! Before `activate`: the app asks "is Quick write available here?" whenever
//! its settings open, also while the feature is off. So a child that was only
//! started looks and touches nothing: no script, no shortcut, no permission
//! dialog, no accessibility switch, no key watcher, no guard. That also means that
//! it knows no window: `probe` answers `unreadable`.

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use dbus::blocking::Connection;
use serde_json::{Value, json};

use super::portal::{self, Access};
use super::proto::{self, Request};
use super::{
    Exit, Facts, Msg, Out, Own, TICK, caps, clipboard, conn, connect, has_display, keys,
    output_gone, probe, with_deadline,
};
use crate::abort_watch::{call, kglobalaccel_owner};

const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const A11Y: &str = "org.a11y.Bus";
/// One look at the Wayland globals.
const GLOBALS: Duration = Duration::from_millis(800);

/// What the passive child can do, for tests behind a trait.
pub trait Looker {
    fn look(&self) -> Facts;
}

fn is_owned(conn: &Connection, name: &str) -> bool {
    call(conn, DBUS, DBUS_PATH, DBUS, "NameHasOwner", |m| {
        m.append1(name)
    })
    .is_ok_and(|r| r.read1::<bool>().unwrap_or(false))
}

pub fn kwin_is_there() -> bool {
    connect().is_ok_and(|c| is_owned(&c, "org.kde.KWin"))
}

/// Is a name on the bus, or would the bus start it? Asking does not start it.
fn is_there(conn: &Connection, name: &str) -> bool {
    is_owned(conn, name)
        || call(conn, DBUS, DBUS_PATH, DBUS, "ListActivatableNames", |m| m).is_ok_and(|r| {
            r.read1::<Vec<String>>()
                .is_ok_and(|l| l.iter().any(|n| n == name))
        })
}

/// Does a running portal lack the interface that presses keys? A portal that is
/// not running is not started for the question.
fn no_remote_desktop(conn: &Connection) -> bool {
    let version = call(
        conn,
        PORTAL,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.DBus.Properties",
        "Get",
        |m| m.append2("org.freedesktop.portal.RemoteDesktop", "version"),
    );
    version.is_err_and(|e| portal::says_missing(e.name()))
}

/// Everything that can be told by looking.
pub fn look(app_id: &str, x11_bridge: Option<&Path>) -> Facts {
    let conn = connect().ok();
    let ask = |f: fn(&Connection) -> bool| conn.as_ref().is_some_and(f);
    let clipboard = with_deadline(GLOBALS, || {
        Some(clipboard::available(&conn::Conn::connect().ok()?.globals))
    });
    Facts {
        eavesdrops: keys::Eavesdrops::current(),
        display: has_display(),
        watcher_problem: match x11_bridge {
            None => Some("no key watcher was given".into()),
            Some(p) if !p.is_file() => Some("the key watcher is missing".into()),
            Some(_) => None,
        },
        clipboard: clipboard.unwrap_or(false),
        field: ask(|c| is_there(c, A11Y)),
        // Known only once it was taken.
        lease: false,
        // Asked for when it counts.
        lock: true,
        taken: false,
        wants_modifier: true,
        letter_ends: super::letter_ends_a_hold(),
        swallow: ask(|c| kglobalaccel_owner(c).is_ok()),
        access: match portal::first_access(app_id) {
            Access::Denied => Access::Denied,
            _ if ask(no_remote_desktop) => Access::Missing,
            _ => Access::Unknown,
        },
    }
}

/// Why the passive part ended.
pub enum Next {
    /// The request to answer.
    Activate(Value),
    End(Exit),
}

/// The passive main loop.
pub fn run(
    rx: &Receiver<Msg>,
    out: &Out,
    looker: &impl Looker,
    app_is_alive: impl Fn() -> bool,
) -> Next {
    let mut next_tick = Instant::now() + TICK;
    loop {
        let line = match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
            Ok(Msg::Line(l, _)) => Some(l),
            // `deactivate` came while the action was running: still answered.
            Ok(Msg::Own(_, Own::SetupDone(id, done, message))) => {
                let mut answer = looked(looker);
                answer["done"] = done.into();
                answer["message"] = message.into();
                out.respond(&id, Ok(answer));
                None
            }
            // Other late messages of a session that was deactivated.
            Ok(Msg::Own(..)) | Err(RecvTimeoutError::Timeout) => None,
            Ok(Msg::Eof | Msg::Signal | Msg::StdoutClosed)
            | Err(RecvTimeoutError::Disconnected) => {
                return Next::End(Exit::Asked);
            }
            Ok(Msg::Panicked) => return Next::End(Exit::Failed("internal error".into())),
        };
        if let Some(line) = line
            && let Some(next) = request(&line, out, looker)
        {
            return next;
        }
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            if output_gone() || !app_is_alive() {
                return Next::End(Exit::Asked);
            }
        }
    }
}

fn looked(looker: &impl Looker) -> Value {
    json!({"caps": caps(&looker.look()), "keys": {"bound": [], "refused": {}}})
}

fn request(line: &str, out: &Out, looker: &impl Looker) -> Option<Next> {
    let (id, req) = match proto::parse_request(line) {
        Ok(r) => r,
        Err((id, e)) => {
            out.respond(&id, Err(anyhow!(e)));
            return None;
        }
    };
    let result = match req {
        Request::Activate => return Some(Next::Activate(id)),
        Request::Quit => {
            out.respond(&id, Ok(proto::empty()));
            return Some(Next::End(Exit::Asked));
        }
        // Nothing is held.
        Request::Deactivate | Request::PauseKeys { .. } => Ok(proto::empty()),
        Request::Recheck => Ok(looked(looker)),
        Request::Probe => Ok(probe::not_looked()),
        _ => Err(anyhow!("Quick write is not active")),
    };
    out.respond(&id, result);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc;

    struct Fake(Cell<u32>);

    impl Looker for Fake {
        fn look(&self) -> Facts {
            self.0.set(self.0.get() + 1);
            Facts {
                eavesdrops: keys::Eavesdrops::None,
                display: true,
                watcher_problem: None,
                clipboard: true,
                field: true,
                lease: false,
                lock: true,
                swallow: true,
                taken: false,
                wants_modifier: true,
                letter_ends: false,
                access: Access::Unknown,
            }
        }
    }

    fn drive(lines: &[&str], last: Msg) -> (Next, Vec<Value>) {
        let (tx, rx) = mpsc::channel();
        for l in lines {
            tx.send(Msg::Line((*l).to_owned(), Instant::now())).unwrap();
        }
        tx.send(last).unwrap();
        let (out, answers) = Out::for_tests();
        let next = run(&rx, &out, &Fake(Cell::new(0)), || true);
        out.flush();
        (next, answers.try_iter().collect())
    }

    #[test]
    fn only_looking_is_answered_before_activate() {
        let refused = [
            r#"{"id":1,"op":"set-keys","talk":"off","card":"off","dictate":"right-control"}"#,
            r#"{"id":1,"op":"swallow","keys":["escape"]}"#,
            r#"{"id":1,"op":"swallow-off"}"#,
            r#"{"id":1,"op":"paste","hwnd":1}"#,
            r#"{"id":1,"op":"focus","hwnd":1}"#,
            r#"{"id":1,"op":"hud","action":"prepare"}"#,
            r#"{"id":1,"op":"hud","action":"show"}"#,
            r#"{"id":1,"op":"clip-read"}"#,
            r#"{"id":1,"op":"clip-read-text"}"#,
            r#"{"id":1,"op":"clip-has","format":"x"}"#,
            r#"{"id":1,"op":"clip-write","items":[]}"#,
            r#"{"id":1,"op":"clip-clear"}"#,
            r#"{"id":1,"op":"read-window","hwnd":1}"#,
            r#"{"id":1,"op":"trim-selection","text":"x"}"#,
            r#"{"id":1,"op":"last-result","text":"x"}"#,
            r#"{"id":1,"op":"setup-run","step":"kde-forward-modifiers"}"#,
        ];
        let (next, answers) = drive(&refused, Msg::Eof);
        assert!(matches!(next, Next::End(Exit::Asked)));
        assert_eq!(answers.len(), refused.len());
        for (v, l) in answers.iter().zip(refused) {
            assert_eq!(v["ok"], false, "{l}: {v}");
        }
        let (_, answers) = drive(
            &[
                r#"{"id":1,"op":"recheck"}"#,
                r#"{"id":2,"op":"probe"}"#,
                r#"{"id":3,"op":"deactivate"}"#,
                r#"{"id":4,"op":"pause-keys","on":true}"#,
            ],
            Msg::Signal,
        );
        assert!(answers.iter().all(|v| v["ok"] == true), "{answers:?}");
        assert_eq!(answers[1]["result"]["verdict"], "unreadable");
        assert_eq!(answers[1]["result"]["hwnd"], 0);
        let caps = &answers[0]["result"]["caps"];
        assert_eq!(caps["paste"], "unknown");
        assert_eq!(caps["setup"][0]["for"], json!(["keys"]), "{caps}");
    }

    #[test]
    fn activate_quit_and_a_closed_stdout_end_it() {
        let (next, answers) = drive(&[r#"{"id":9,"op":"activate"}"#], Msg::Eof);
        assert!(matches!(next, Next::Activate(id) if id == 9));
        assert!(answers.is_empty(), "answered once it is active");
        let (next, answers) = drive(&[r#"{"id":9,"op":"quit"}"#], Msg::Panicked);
        assert!(matches!(next, Next::End(Exit::Asked)) && answers[0]["ok"] == true);
        let (next, _) = drive(&[], Msg::StdoutClosed);
        assert!(matches!(next, Next::End(Exit::Asked)));
    }

    #[test]
    fn a_step_that_ends_after_deactivate_is_answered() {
        let (tx, rx) = mpsc::channel();
        let late = Own::SetupDone(5.into(), true, "Done.".into());
        tx.send(Msg::Own(1, late)).unwrap();
        tx.send(Msg::Own(1, Own::Access)).unwrap();
        tx.send(Msg::Eof).unwrap();
        let (out, answers) = Out::for_tests();
        run(&rx, &out, &Fake(Cell::new(0)), || true);
        out.flush();
        let v: Vec<Value> = answers.try_iter().collect();
        assert_eq!(v.len(), 1);
        assert_eq!(
            (&v[0]["id"], &v[0]["result"]["done"]),
            (&json!(5), &json!(true))
        );
        assert_eq!(v[0]["result"]["caps"]["paste"], "unknown");
    }

    #[test]
    fn it_ends_with_the_app() {
        let (_tx, rx) = mpsc::channel();
        let (out, _answers) = Out::for_tests();
        let next = run(&rx, &out, &Fake(Cell::new(0)), || false);
        assert!(matches!(next, Next::End(Exit::Asked)));
    }
}
