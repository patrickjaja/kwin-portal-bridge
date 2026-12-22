//! `quick-write` from `activate` to its end, on a fake desktop.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use common::{Bus, Desktop, FIXED, Portal, Talk, WAIT, bus, code, files, start_as};
use serde_json::{Value, json};

const PROGRAM: &str = env!("CARGO_BIN_EXE_kwin-portal-bridge");

/// A key watcher that starts and does nothing.
fn watcher(home: &Path) -> PathBuf {
    let path = home.join("watcher");
    std::fs::write(
        &path,
        "#!/bin/sh\necho '{\"ev\":\"ready\"}'\ncat >/dev/null\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// A key watcher that reports a short hold for every `set-keys` with a key.
fn holding_watcher(home: &Path) -> PathBuf {
    let path = watcher(home);
    let hold = |down| json!({"ev": "hold", "key": "dictate", "down": down});
    let text = format!(
        "#!/bin/sh\necho '{{\"ev\":\"ready\"}}'\nwhile read -r l; do case $l in *right-*) echo '{}'; echo '{}';; esac; done\n",
        hold(true),
        hold(false)
    );
    std::fs::write(&path, text).unwrap();
    path
}

fn run(bus: &Bus, home: &Path, program: &Path) -> (Child, Talk) {
    run_with(bus, home, program, &watcher(home))
}

fn run_with(bus: &Bus, home: &Path, program: &Path, watcher: &Path) -> (Child, Talk) {
    run_as(bus, home, program, watcher, "test.App")
}

fn run_as(bus: &Bus, home: &Path, program: &Path, watcher: &Path, app_id: &str) -> (Child, Talk) {
    let (mut child, rx) = start_as(bus, home, program, watcher, app_id);
    let talk = Talk::new(&mut child, rx);
    let ready = talk.lines.recv_timeout(WAIT).unwrap();
    assert_eq!(ready["ev"], "ready", "{ready}");
    (child, talk)
}

fn activate(talk: &mut Talk) -> Value {
    let v = talk.ask(json!({"op": "activate"}));
    assert_eq!(v["ok"], true, "{v}");
    v["result"]["caps"].clone()
}

fn kill(pid: u32) {
    let done = Command::new("kill").args(["-9", &pid.to_string()]).status();
    assert!(done.unwrap().success());
}

fn guard_of(child: &Child) -> u32 {
    let out = Command::new("pgrep")
        .args(["-P", &child.id().to_string(), "-f", "quick-write-guard"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// A package update while the settings are open. And an AppImage, whose file
/// system goes away with the app: the guard needs nothing of it.
#[test]
fn a_program_file_that_is_gone_stops_neither_activation_nor_the_guard() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let program = home.path().join("kwin-portal-bridge");
    std::fs::copy(PROGRAM, &program).unwrap();
    let (mut child, mut talk) = run(&bus, home.path(), &program);
    std::fs::remove_file(&program).unwrap();
    activate(&mut talk);
    let exe = std::fs::read_link(format!("/proc/{}/exe", guard_of(&child))).unwrap();
    assert!(exe.to_string_lossy().starts_with("/memfd:"), "{exe:?}");
    assert!(bus.desktop().accessibility);
    kill(child.id());
    code(&mut child);
    bus.until("everything is put back", |d| {
        d.scripts.is_empty() && !d.accessibility
    });
}

#[test]
fn a_question_that_kwin_never_answers_leaves_no_script() {
    for signal in ["-9", "-TERM"] {
        let Some(bus) = bus() else { return };
        let home = tempfile::tempdir().unwrap();
        let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
        activate(&mut talk);
        bus.desktop().hangs = true;
        talk.send(json!({"op": "probe"}));
        bus.until("the question", |d| d.scripts.len() == 2);
        {
            let d = bus.desktop();
            assert!(d.scripts[1].0.starts_with("claude-quick-write-list-"));
            // It also ends by itself.
            let last = d.files.last().unwrap().lines().last().unwrap();
            assert!(last.contains("unloadScript") && last.contains(&d.scripts[1].0));
        }
        let pid = child.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
        code(&mut child);
        bus.until(signal, |d| d.scripts.is_empty());
        // And it stays that way: nothing loads the script again.
        std::thread::sleep(Duration::from_millis(300));
        assert!(bus.desktop().scripts.is_empty());
    }
}

/// Child and guard killed together: the switch stays on, a child that was only
/// started leaves it alone, and the next `activate` takes it over.
#[test]
fn a_stale_accessibility_lease_ends_with_the_next_activation() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    assert!(bus.desktop().accessibility);
    kill(guard_of(&child));
    kill(child.id());
    code(&mut child);
    assert!(bus.desktop().accessibility, "nobody is left to put it back");

    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    talk.ask(json!({"op": "recheck"}));
    assert!(bus.desktop().accessibility, "only started: nothing changes");
    activate(&mut talk);
    assert!(bus.desktop().accessibility);
    assert_eq!(talk.ask(json!({"op": "deactivate"}))["ok"], true);
    assert!(!bus.desktop().accessibility);
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

/// A hold, and its first line.
fn hold(talk: &mut Talk) {
    let key = "right-control";
    talk.events.clear();
    talk.ask(json!({"op": "set-keys", "talk": "off", "card": "off", "dictate": key}));
    assert!(talk.events.iter().any(|e| e["ev"] == "hold"), "a hold");
}

fn switched(bus: &Bus) -> usize {
    let d = bus.desktop();
    let sets = d.calls.iter().filter(|c| c.ends_with("Properties.Set"));
    sets.count()
}

/// Another program turns the switch off while Quick write runs: the next hold
/// turns it on, once, and the end still puts it back.
#[test]
fn a_hold_turns_the_accessibility_switch_on_again() {
    for by_kill in [false, true] {
        let Some(bus) = bus() else { return };
        let home = tempfile::tempdir().unwrap();
        let keys = holding_watcher(home.path());
        let (mut child, mut talk) = run_with(&bus, home.path(), Path::new(PROGRAM), &keys);
        activate(&mut talk);
        assert!(bus.desktop().accessibility);
        assert_eq!(switched(&bus), 1);
        for n in 2..4 {
            bus.desktop().accessibility = false;
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !bus.desktop().accessibility,
                "nothing happens between holds"
            );
            hold(&mut talk);
            bus.until("on again", |d| d.accessibility);
            assert_eq!(switched(&bus), n, "one write per hold that found it off");
        }
        if by_kill {
            kill(child.id());
            code(&mut child);
        } else {
            drop(talk);
            assert_eq!(code(&mut child), Some(0));
        }
        bus.until("put back", |d| !d.accessibility);
    }
}

/// On before Claude started: not ours, whatever happens to be held.
#[test]
fn a_switch_that_was_on_is_never_written() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    bus.desktop().accessibility = true;
    let keys = holding_watcher(home.path());
    let (mut child, mut talk) = run_with(&bus, home.path(), Path::new(PROGRAM), &keys);
    activate(&mut talk);
    for _ in 0..3 {
        hold(&mut talk);
    }
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
    assert_eq!(switched(&bus), 0);
    assert!(bus.desktop().accessibility);
}

/// Two profiles share the switch. The one that turns it on again holds it
/// alone until the other one's next hold.
#[test]
fn two_profiles_share_the_switch_again_after_a_hold_each() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let keys = holding_watcher(home.path());
    let start = |app_id| run_as(&bus, home.path(), Path::new(PROGRAM), &keys, app_id);
    let (mut a, mut ta) = start("test.App");
    let (mut b, mut tb) = start("test.App-work");
    activate(&mut ta);
    activate(&mut tb);
    bus.desktop().accessibility = false;
    hold(&mut ta);
    bus.until("on again", |d| d.accessibility);
    let holders = || {
        let leases = files(&home.path().join("state"));
        let lease = leases.iter().find(|f| f.ends_with("is-enabled-lease.json"));
        lease.map_or_else(String::new, |f| {
            std::fs::read_to_string(f).unwrap_or_default()
        })
    };
    let b_pid = format!("\"pid\":{},", b.id());
    assert!(
        !holders().contains(&b_pid),
        "only the one that turned it on"
    );
    hold(&mut tb);
    bus.until("the other one joins", |_| holders().contains(&b_pid));
    drop(ta);
    assert_eq!(code(&mut a), Some(0));
    assert!(bus.desktop().accessibility, "the other one still needs it");
    assert_eq!(switched(&bus), 2);
    drop(tb);
    assert_eq!(code(&mut b), Some(0));
    assert!(!bus.desktop().accessibility);
}

#[test]
fn an_unknown_lock_is_said_and_a_failed_permission_is_tried_again() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    bus.desktop().locked = None;
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    let about_lock = |c: &Value| c["notes"].to_string().contains("screen is locked");
    assert!(about_lock(&activate(&mut talk)));
    // A portal that never finishes what it was asked for does not hold this up
    // for ever.
    let caps = talk.caps(|c| c["paste"] == "failed");
    assert_eq!(caps["setup"][0]["id"], "kde-allow-paste", "{caps}");
    assert_eq!(caps["setup"][0]["for"], json!(["paste"]));
    let tries = |d: &Desktop| {
        d.calls
            .iter()
            .filter(|c| c.ends_with("RemoteDesktop.CreateSession"))
            .count()
    };
    let first = tries(&bus.desktop());
    assert!(first > 0);
    // No key without a layout, and never an error the app has to guess about.
    let v = talk.ask(json!({"op": "paste", "hwnd": 1}));
    assert_eq!(v["result"]["pasted"], false, "{v}");
    assert!(v["result"]["reason"].is_string(), "{v}");
    // `recheck`: the lock screen answers now, and the portal is asked again.
    bus.desktop().locked = Some(false);
    bus.desktop().portal = Portal::Refuses;
    let v = talk.ask(json!({"op": "recheck"}));
    assert!(!about_lock(&v["result"]["caps"]), "{v}");
    bus.until("another try", |d| tries(d) > first);
    assert!(bus.desktop().scripts.iter().any(|(n, _)| n == FIXED));
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
    assert!(bus.desktop().scripts.is_empty());
}

/// The user is not asked again and does nothing: the token makes it silent.
#[test]
fn a_restarted_portal_is_noticed_and_opened_again() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    bus.desktop().portal = Portal::Allows;
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    talk.caps(|c| c["paste"] == "ready");
    assert_eq!(bus.desktop().tokens, [None]);
    bus.desktop().portal_restarts = true;
    let caps = talk.caps(|c| c["paste"] == "failed");
    assert_eq!(caps["setup"][0]["for"], json!(["paste"]), "{caps}");
    // It can be open before the answer goes out; then no event follows.
    let mut caps = talk.ask(json!({"op": "recheck"}))["result"]["caps"].clone();
    if caps["paste"] != "ready" {
        caps = talk.caps(|c| c["paste"] == "ready");
    }
    assert_eq!(caps["setup"], json!([]), "{caps}");
    assert_eq!(bus.desktop().tokens, [None, Some("t1".to_owned())]);
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

/// KWin gives a script a path only when its number is free, so programs that
/// load at the same time must not get in each other's way.
#[test]
fn many_questions_at_the_same_time_are_all_answered() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    std::thread::scope(|s| {
        for _ in 0..6 {
            s.spawn(|| {
                for _ in 0..12 {
                    let out = Command::new(PROGRAM)
                        .arg("windows")
                        .env_clear()
                        .env("HOME", home.path())
                        .env("XDG_RUNTIME_DIR", home.path())
                        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
                        .output()
                        .unwrap();
                    let err = String::from_utf8_lossy(&out.stderr);
                    assert!(out.status.success(), "{err}");
                }
            });
        }
    });
    bus.until("no script is left", |d| d.scripts.is_empty());
}
