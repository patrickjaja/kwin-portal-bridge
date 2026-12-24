//! `quick-write` from `activate` to its end, on a fake desktop.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use common::{Bus, Desktop, FIXED, Portal, Talk, WAIT, bus, code, files, start_as};
use serde_json::{Value, json};

const PROGRAM: &str = env!("CARGO_BIN_EXE_kwin-portal-bridge");

/// By another process: a descriptor of this one, open for writing, would be
/// inherited by whatever another test starts in that moment, and the program
/// could not be run ("Text file busy").
fn write_program(path: &Path, text: &str) {
    let script = r#"printf %s "$2" > "$1" && chmod 700 "$1""#;
    let done = Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(path)
        .arg(text)
        .status();
    assert!(done.unwrap().success());
}

/// A key watcher that starts and does nothing.
fn watcher(home: &Path) -> PathBuf {
    let path = home.join("watcher");
    write_program(
        &path,
        "#!/bin/sh\necho '{\"ev\":\"ready\"}'\ncat >/dev/null\n",
    );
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
    write_program(&path, &text);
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
    // By another process, see `write_program`.
    let copied = Command::new("cp").arg(PROGRAM).arg(&program).status();
    assert!(copied.unwrap().success());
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

const HOLDS: &str = "claude-quick-write-hold-test.App";
const CARD: &str = "claude-quick-write-test.App";
const DICTATE: &str = "_k_session:quick-write-hold-dictate";
const F8: i32 = 0x0100_0037;
const F9: i32 = 0x0100_0038;

/// Writes what it is asked to a file and serves every key.
fn noting_watcher(home: &Path) -> PathBuf {
    let path = watcher(home);
    let text = format!(
        "#!/bin/sh\necho '{{\"ev\":\"ready\"}}'\nwhile read -r l; do echo \"$l\" >> {}; done\n",
        home.join("asked").display()
    );
    write_program(&path, &text);
    path
}

fn set_keys(talk: &mut Talk, dictate: &str, card: &str) -> Value {
    let v = talk.ask(json!({"op": "set-keys", "talk": "off", "card": card, "dictate": dictate}));
    assert_eq!(v["ok"], true, "{v}");
    v["result"].clone()
}

fn next_event(talk: &mut Talk, name: &str) -> Value {
    loop {
        let v = if talk.events.is_empty() {
            talk.lines.recv_timeout(WAIT).expect(name)
        } else {
            talk.events.remove(0)
        };
        if v["ev"] == name {
            return v;
        }
    }
}

fn signal(bus: &Bus, action: &str, what: &'static str) {
    let s = (HOLDS.to_owned(), action.to_owned(), what);
    bus.desktop().signals.push(s);
}

#[test]
fn a_function_key_is_taken_holds_and_is_given_back() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    // Somebody else's F9, and what a killed predecessor left.
    let present = ("kwin".to_owned(), "Present Windows".to_owned());
    bus.desktop().shortcuts.insert(present.clone(), vec![F9]);
    let old = (HOLDS.to_owned(), "_k_session:quick-write-hold-talk".into());
    bus.desktop().shortcuts.insert(old, vec![F8 + 5]);
    let keys = noting_watcher(home.path());
    let (mut child, mut talk) = run_with(&bus, home.path(), Path::new(PROGRAM), &keys);
    let classes = activate(&mut talk)["holdKeys"]["classes"].clone();
    assert_eq!(classes["function"], "taken", "{classes}");
    assert_eq!(classes["left-modifier"], "shared");
    bus.until("the leftover goes", |d| d.actions(HOLDS).is_empty());

    let v = set_keys(&mut talk, "f8", "f9");
    assert_eq!(
        v,
        json!({
            "bound": ["dictate"],
            "refused": {"card": "F9 is already used by kwin: Present Windows"},
            "detail": {
                "dictate": {"cost": "taken"},
                "card": {"code": "owned", "owner": "kwin: Present Windows"}
            }
        })
    );
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F8][..])]);

    talk.events.clear();
    signal(&bus, DICTATE, "Pressed");
    let on = json!({"ev": "hold", "key": "dictate", "down": true});
    assert_eq!(next_event(&mut talk, "hold"), on);
    signal(&bus, DICTATE, "Released");
    let off = json!({"ev": "hold", "key": "dictate", "down": false});
    assert_eq!(next_event(&mut talk, "hold"), off);
    // The watcher was told, so that it starts nothing meanwhile.
    let asked = || -> Vec<Value> {
        let all = std::fs::read_to_string(home.path().join("asked")).unwrap();
        // The last line can be half there.
        all.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    let told = |on: bool| {
        bus.until("the watcher hears of it", |_| {
            asked().contains(&json!({"op": "taken", "on": on}))
        });
    };
    told(true);
    told(false);
    let no_key = |v: &Value| v["op"] == "taken" || v["dictate"] == "off";
    assert!(asked().iter().all(no_key));

    // The other one is free now; the first moves to it.
    bus.desktop().shortcuts.remove(&present);
    assert_eq!(
        set_keys(&mut talk, "f9", "off")["bound"],
        json!(["dictate"])
    );
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F9][..])]);
    // Back to a modifier: nothing of it stays.
    set_keys(&mut talk, "right-control", "off");
    assert!(bus.desktop().actions(HOLDS).is_empty());

    set_keys(&mut talk, "f8", "off");
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
    assert!(bus.desktop().shortcuts.is_empty());
}

/// Upstream's Quick write leaves its entries in KDE's list. They hold no key.
#[test]
fn entries_of_a_program_that_is_gone_do_not_block_a_key() {
    const ESC: i32 = 0x0100_0000;
    const CTRL_ESC: i32 = 0x0500_0000;
    const CTRL_SHIFT_ESC: i32 = 0x0700_0000;
    const THEIRS: &str = "com.anthropic.Claude.Dictation";
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let theirs: BTreeMap<(String, String), Vec<i32>> = [
        ("cancel", ESC),
        ("cancel-ctrl", CTRL_ESC),
        ("cancel-ctrl-shift", CTRL_SHIFT_ESC),
        ("hold", F8),
    ]
    .map(|(a, k)| ((THEIRS.to_owned(), a.to_owned()), vec![k]))
    .into();
    bus.desktop().shortcuts.extend(theirs.clone());
    bus.desktop().idle.insert(THEIRS.into());
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    // The sentences about Escape that came with it.
    let swallow = |talk: &mut Talk, keys: Value| -> Vec<String> {
        assert_eq!(talk.ask(json!({"op": "swallow", "keys": keys}))["ok"], true);
        let said = talk.events.iter().filter(|e| e["ev"] == "error");
        said.map(|e| e["msg"].as_str().unwrap().to_owned())
            .filter(|m| m.contains("Escape"))
            .collect()
    };

    assert!(swallow(&mut talk, json!(["escape"])).is_empty());
    let ours = |d: &Desktop| d.actions(CARD).iter().flat_map(|a| a.1.to_vec()).collect();
    let taken: Vec<i32> = ours(&bus.desktop());
    assert!(
        [ESC, CTRL_ESC, CTRL_SHIFT_ESC]
            .iter()
            .all(|k| taken.contains(k))
    );
    let bound = set_keys(&mut talk, "f8", "off")["bound"].clone();
    assert_eq!(bound, json!(["dictate"]));

    // It runs again, in another profile: told, and refused with the next card.
    // A dictation that goes on ends.
    talk.events.clear();
    swallow(&mut talk, json!([]));
    signal(&bus, DICTATE, "Pressed");
    assert_eq!(next_event(&mut talk, "hold")["down"], true);
    bus.desktop().idle.clear();
    assert_eq!(next_event(&mut talk, "hold")["down"], false);
    let v = talk.caps_event(|v| v["keys"]["refused"]["dictate"].is_string());
    assert_eq!(
        v["keys"]["detail"]["dictate"],
        json!({"code": "owned", "owner": format!("{THEIRS}: hold")})
    );
    assert!(bus.desktop().actions(HOLDS).is_empty());
    let said = swallow(&mut talk, json!(["escape"]));
    let sentence = "Escape is already used by a global shortcut \
        (com.anthropic.Claude.Dictation: cancel), so Quick write cannot use it.";
    assert_eq!(said, [sentence]);
    assert!(bus.desktop().actions(CARD).is_empty());

    // And it is gone again.
    bus.desktop().idle.insert(THEIRS.into());
    talk.events.clear();
    swallow(&mut talk, json!([]));
    assert!(swallow(&mut talk, json!(["escape"])).is_empty());
    assert_eq!(bus.desktop().actions(CARD).len(), 1);
    let v = talk.ask(json!({"op": "recheck"}))["result"].clone();
    assert_eq!(v["keys"]["bound"], json!(["dictate"]));

    drop(talk);
    assert_eq!(code(&mut child), Some(0));
    assert_eq!(bus.desktop().shortcuts, theirs, "theirs stay as they were");
}

/// KDE looks for the last key alone first: `Meta+K, F8` could never be completed
/// beside our F8, so its program would lose it when it comes back.
#[test]
fn sequences_of_a_program_that_is_gone_block_their_keys() {
    const ESC: i32 = 0x0100_0000;
    const META_K: i32 = 0x1000_004b;
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let id = |a: &str| ("some-app".to_owned(), a.to_owned());
    bus.desktop().sequences = BTreeMap::from([
        (id("leave"), vec![ESC, 0x58]),
        (id("run"), vec![META_K, F8]),
    ]);
    bus.desktop().idle.insert("some-app".into());
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    let v = set_keys(&mut talk, "f8", "f9");
    assert_eq!(v["bound"], json!(["card"]));
    assert_eq!(
        v["refused"]["dictate"],
        "F8 is already used by some-app: run"
    );
    talk.ask(json!({"op": "swallow", "keys": ["escape", "tab"]}));
    assert_eq!(bus.desktop().actions(CARD).len(), 1, "only Tab");
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

/// There a listed key is given to nobody else, so the entry is the reason.
#[test]
fn before_plasma_6_7_the_entry_of_a_program_that_is_gone_is_named() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let theirs = ("some-app".to_owned(), "x".to_owned());
    bus.desktop().shortcuts.insert(theirs.clone(), vec![F8]);
    bus.desktop().idle.insert("some-app".into());
    bus.desktop().one_owner = true;
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    let v = set_keys(&mut talk, "f8", "f9");
    assert_eq!(v["bound"], json!(["card"]));
    let why = json!({"code": "owned", "owner": "some-app: x"});
    assert_eq!(v["detail"]["dictate"], why);
    assert_eq!(
        bus.desktop().actions(HOLDS).len(),
        1,
        "nothing is left of it"
    );
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
    assert_eq!(
        bus.desktop().shortcuts,
        BTreeMap::from([(theirs, vec![F8])])
    );
}

#[test]
fn no_way_out_leaves_a_function_key_dead() {
    for signal in ["-9", "-TERM"] {
        let Some(bus) = bus() else { return };
        let home = tempfile::tempdir().unwrap();
        let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
        activate(&mut talk);
        set_keys(&mut talk, "f8", "off");
        talk.ask(json!({"op": "swallow", "keys": ["escape"]}));
        assert_eq!(bus.desktop().shortcuts.len(), 2);
        let pid = child.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
        code(&mut child);
        bus.until(signal, |d| d.shortcuts.is_empty());
    }
    // Child and guard at once: the next activation cleans up.
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    set_keys(&mut talk, "f8", "off");
    kill(guard_of(&child));
    kill(child.id());
    code(&mut child);
    assert_eq!(bus.desktop().actions(HOLDS).len(), 1);
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    activate(&mut talk);
    bus.until("the next one", |d| d.shortcuts.is_empty());
    assert_eq!(talk.ask(json!({"op": "deactivate"}))["ok"], true);
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

#[test]
fn a_recording_gets_every_key_for_a_while() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let keys = noting_watcher(home.path());
    let (mut child, mut talk) = run_with(&bus, home.path(), Path::new(PROGRAM), &keys);
    // Not active: nothing is held.
    assert_eq!(
        talk.ask(json!({"op": "pause-keys", "on": true}))["ok"],
        true
    );
    activate(&mut talk);
    set_keys(&mut talk, "f8", "off");
    talk.ask(json!({"op": "swallow", "keys": ["escape"]}));
    let count = |c: &str| bus.desktop().actions(c).len();
    assert_eq!((count(HOLDS), count(CARD)), (1, 1));

    signal(&bus, DICTATE, "Pressed");
    assert_eq!(next_event(&mut talk, "hold")["down"], true);
    let v = talk.ask(json!({"op": "pause-keys", "on": true}));
    assert_eq!((&v["ok"], &v["result"]), (&json!(true), &json!({})));
    assert_eq!((count(HOLDS), count(CARD)), (0, 0));
    assert_eq!(next_event(&mut talk, "hold")["down"], false, "it ends");
    // Asked for meanwhile: later.
    talk.ask(json!({"op": "swallow", "keys": ["escape", "tab"]}));
    assert_eq!(count(CARD), 0);
    assert_eq!(
        talk.ask(json!({"op": "pause-keys", "on": false}))["ok"],
        true
    );
    assert_eq!((count(HOLDS), count(CARD)), (1, 2));

    // New keys end it too.
    talk.ask(json!({"op": "pause-keys", "on": true}));
    set_keys(&mut talk, "f9", "off");
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F9][..])]);
    assert_eq!(count(CARD), 2);
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

/// What becomes of a key later is told with the capabilities.
#[test]
fn a_key_counts_only_when_kde_gave_it_and_late_refusals_are_told() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    let keys = noting_watcher(home.path());
    let (mut child, mut talk) = run_with(&bus, home.path(), Path::new(PROGRAM), &keys);
    activate(&mut talk);
    assert_eq!(
        set_keys(&mut talk, "f8", "off")["bound"],
        json!(["dictate"])
    );

    // F8 cannot be given back, so F9 is not there yet.
    bus.desktop().no_changes = true;
    let v = set_keys(&mut talk, "f9", "off");
    assert_eq!(v["bound"], json!([]));
    assert!(v["refused"]["dictate"].is_string(), "{v}");
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F8][..])]);
    // It works a moment later.
    talk.events.clear();
    bus.desktop().no_changes = false;
    let v = talk.caps_event(|v| v["keys"]["bound"] == json!(["dictate"]));
    assert_eq!(v["keys"]["detail"]["dictate"]["cost"], "taken");
    assert_eq!(v["caps"]["keys"], "modifier");
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F9][..])]);

    // Lent for a recording. A fresh look does not end that.
    talk.ask(json!({"op": "pause-keys", "on": true}));
    let v = talk.ask(json!({"op": "recheck"}))["result"].clone();
    assert_eq!(v["keys"]["bound"], json!(["dictate"]));
    talk.ask(json!({"op": "activate"}));
    assert!(bus.desktop().actions(HOLDS).is_empty());
    // Meanwhile somebody else took the key.
    let other = ("some-app".to_owned(), "x".to_owned());
    bus.desktop().shortcuts.insert(other.clone(), vec![F9]);
    talk.ask(json!({"op": "pause-keys", "on": false}));
    let v = talk.caps_event(|v| v["keys"]["refused"]["dictate"].is_string());
    assert_eq!(v["keys"]["detail"]["dictate"]["owner"], "some-app: x");
    assert_eq!(
        (&v["keys"]["bound"], &v["caps"]["keys"]),
        (&json!([]), &json!("modifier"))
    );
    // It is free again: looked at with the next question.
    bus.desktop().shortcuts.remove(&other);
    let v = talk.ask(json!({"op": "recheck"}))["result"].clone();
    assert_eq!(v["keys"]["bound"], json!(["dictate"]));
    // kglobalaccel is replaced by a new one, which knows no key.
    talk.events.clear();
    bus.desktop().kga_restarts = true;
    let gone = talk.caps_event(|v| v["keys"]["bound"] == json!([]));
    assert_eq!(gone["caps"]["swallow"], false, "{gone}");
    let back = talk.caps_event(|_| true);
    assert_eq!(back["caps"]["swallow"], true, "{back}");
    assert_eq!(back["keys"]["bound"], json!(["dictate"]), "at once");
    assert_eq!(bus.desktop().actions(HOLDS), [(DICTATE, &[F9][..])]);
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}

/// The user told KDE to never pass keys to X11 apps.
#[test]
fn a_function_key_works_without_key_forwarding() {
    let Some(bus) = bus() else { return };
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".config")).unwrap();
    let setting = "[Xwayland]\nXwaylandEavesdrops=None\n";
    std::fs::write(home.path().join(".config/kwinrc"), setting).unwrap();
    let (mut child, mut talk) = run(&bus, home.path(), Path::new(PROGRAM));
    let caps = activate(&mut talk);
    assert_eq!(caps["keys"], "none");
    assert_eq!(caps["holdKeys"]["classes"], json!({"function": "taken"}));
    assert_eq!(caps["setup"][0]["id"], "kde-forward-modifiers");
    let v = set_keys(&mut talk, "right-control", "f8");
    assert_eq!(v["bound"], json!(["card"]));
    assert!(v["refused"]["dictate"].is_string(), "{v}");
    let caps = talk.caps(|c| c["keys"] == "modifier");
    assert_eq!(
        caps["setup"][0]["for"],
        json!(["keys"]),
        "one still needs it"
    );
    set_keys(&mut talk, "f8", "off");
    let caps = talk.caps(|c| c["setup"] == json!([]));
    assert_eq!(caps["keys"], "modifier");
    set_keys(&mut talk, "right-control", "off");
    talk.caps(|c| c["keys"] == "none");
    drop(talk);
    assert_eq!(code(&mut child), Some(0));
}
