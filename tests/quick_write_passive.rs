//! `quick-write` before `activate`, on a fake desktop: it looks and touches
//! nothing.

mod common;

use std::io::Write;
use std::process::Command;
use std::time::Duration;

use common::{WAIT, bus, code, files, start};
use serde_json::json;

#[test]
fn a_child_that_was_only_started_changes_nothing() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let (mut child, rx) = start(&bus, home.path());
    let ready = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(ready["ev"], "ready", "{ready}");
    let caps = &ready["caps"];
    assert_eq!(caps["paste"], "unknown", "{caps}");
    assert_eq!(caps["keys"], "modifier", "{caps}");
    assert_eq!(
        (&caps["swallow"], &caps["field"]),
        (&json!(true), &json!(true))
    );
    let mut stdin = child.stdin.take().unwrap();
    for (id, op) in [
        r#""op":"set-keys","talk":"off","card":"off","dictate":"right-control""#,
        r#""op":"swallow","keys":["escape"]"#,
        r#""op":"hud","action":"show""#,
        r#""op":"paste","hwnd":1"#,
        r#""op":"clip-write","items":[{"mime":"text/plain","text":"x"}]"#,
        r#""op":"setup-run","step":"kde-forward-modifiers""#,
    ]
    .iter()
    .enumerate()
    {
        writeln!(stdin, "{{\"id\":{id},{op}}}").unwrap();
        let v = rx.recv_timeout(WAIT).unwrap();
        assert_eq!((&v["id"], &v["ok"]), (&json!(id), &json!(false)), "{v}");
    }
    // The settings ask these two while the feature is off.
    writeln!(stdin, r#"{{"id":8,"op":"probe"}}"#).unwrap();
    let v = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(v["result"]["verdict"], "unreadable", "{v}");
    assert_eq!(v["result"]["hwnd"], 0, "{v}");
    writeln!(stdin, r#"{{"id":9,"op":"recheck"}}"#).unwrap();
    let v = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(v["result"]["caps"]["paste"], "unknown", "{v}");
    std::thread::sleep(Duration::from_millis(1500));
    let children = Command::new("pgrep")
        .args(["-P", &child.id().to_string()])
        .output();
    if let Ok(o) = children {
        assert!(o.stdout.is_empty(), "no guard and no key watcher");
    }
    drop(stdin);
    assert_eq!(code(&mut child), Some(0));
    // Read-only: no loadScript, no CreateSession, no registration, and nothing
    // on the accessibility bus.
    let desktop = bus.desktop();
    let calls = &desktop.calls;
    assert!(
        calls
            .iter()
            .all(|c| c == "org.freedesktop.DBus.Properties.Get"),
        "{calls:?}"
    );
    assert_eq!(files(home.path()), Vec::<String>::new());
    assert!(!home.path().join("state").exists());
}

#[test]
fn a_closed_stdout_is_the_end_of_the_app() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let (mut child, rx) = start(&bus, home.path());
    rx.recv_timeout(WAIT).unwrap();
    drop(rx);
    let mut stdin = child.stdin.take().unwrap();
    for id in 0..20 {
        // The pipe breaks once the reader has noticed.
        if writeln!(stdin, r#"{{"id":{id},"op":"recheck"}}"#).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(code(&mut child), Some(0));
}
