//! `probe`: who has keyboard focus and what the focused field is, in the shape
//! of upstream's own X11 probe. Unknown never becomes `ready`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cu_atspi::{FocusOutcome, FocusRequest, FocusedElement};
use serde_json::{Map, Value, json};

use super::lease::Holds;
use super::windows::{HudMatch, Win, Windows};
use crate::model::Rect;

/// Limit for one accessibility read inside a probe.
const FIELD_BUDGET: Duration = Duration::from_millis(800);
/// Limit for the whole probe: the caller gives up after 1.5 s.
const PROBE_BUDGET: Duration = Duration::from_millis(1300);

// ---------------------------------------------------------------- identity

/// What the process behind a window is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Process {
    /// `/proc/<pid>/exe`; `None` when the kernel does not tell (other user,
    /// or a program that forbids inspection such as KeePassXC).
    path: Option<String>,
    /// `/proc/<pid>/comm`: readable for every process, at most 15 bytes.
    comm: String,
}

impl Process {
    fn read(pid: u32) -> Self {
        let dir = PathBuf::from(format!("/proc/{pid}"));
        Self {
            path: std::fs::read_link(dir.join("exe"))
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
                // The file was replaced by an update while it runs.
                .map(|p| p.strip_suffix(" (deleted)").unwrap_or(&p).to_owned()),
            comm: std::fs::read_to_string(dir.join("comm"))
                .map(|s| s.trim_end().to_owned())
                .unwrap_or_default(),
        }
    }

    /// File name of the executable, else the process name.
    fn exe(&self) -> String {
        let name = self
            .path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.comm);
        unwrapped(name).to_owned()
    }

    /// The name the program runs under: the script for interpreted programs,
    /// where the executable is only `python3`.
    fn name(&self) -> String {
        let exe = self.exe();
        let comm = unwrapped(&self.comm);
        // The kernel cut a long name: the executable has all of it.
        let cut = self.comm.len() >= 15 && exe.starts_with(comm);
        if comm.is_empty() || cut {
            exe
        } else {
            comm.to_owned()
        }
    }
}

/// nixpkgs runs programs as `.name-wrapped` (comm: cut); users and upstream's
/// app lists know them as `name`.
fn unwrapped(name: &str) -> &str {
    name.strip_prefix('.')
        .and_then(|n| n.split_once("-wrap"))
        .map(|(n, _)| n)
        .filter(|n| !n.is_empty())
        .unwrap_or(name)
}

/// Upstream's `bundleId`: on X11 `<WM_CLASS instance>:<WM_CLASS class>`. A
/// Wayland window has one app id only; the process name stands in for the
/// instance, which is what X11 toolkits put there.
///
/// Upstream compares whole `:` segments with its lists of terminals, password
/// managers, browsers and editors. The last part of a dotted app id gets a
/// segment of its own when the process name is another one (a wrapper).
fn bundle_id(win: &Win, process: &Process) -> String {
    let first = match &win.instance {
        Some(i) if !i.is_empty() => i.clone(),
        _ => process.name(),
    };
    let mut id = format!("{first}:{}", win.app_id);
    if let Some((_, last)) = win.app_id.rsplit_once('.')
        && !last.is_empty()
        && !last.eq_ignore_ascii_case(&first)
    {
        id.push(':');
        id.push_str(last);
    }
    id
}

/// `Name=` of the app's desktop file, else a readable part of what we know.
fn app_name(win: &Win, exe: &str) -> String {
    desktop_entry_name(&win.app_id, &data_dirs())
        .or_else(|| {
            let last = win.app_id.rsplit('.').next().unwrap_or("");
            Some(last.to_owned()).filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| exe.to_owned())
}

fn data_dirs() -> Vec<PathBuf> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let home = env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(".local/share")));
    let system = env("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(system.split(':').map(PathBuf::from))
        .collect()
}

fn desktop_entry_name(app_id: &str, dirs: &[PathBuf]) -> Option<String> {
    if app_id.is_empty() || app_id.contains('/') {
        return None;
    }
    for dir in dirs {
        for id in [app_id.to_owned(), app_id.to_lowercase()] {
            let file = dir.join("applications").join(format!("{id}.desktop"));
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let name = text
                .lines()
                .skip_while(|l| l.trim() != "[Desktop Entry]")
                .skip(1)
                .take_while(|l| !l.trim_start().starts_with('['))
                .find_map(|l| l.strip_prefix("Name="))
                .map(str::trim)
                .filter(|n| !n.is_empty());
            if let Some(n) = name {
                return Some(n.to_owned());
            }
        }
    }
    None
}

// ----------------------------------------------------------------- verdict

/// What is active, before the field is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    /// Claude itself.
    Own,
    /// Quick write's own card.
    Hud,
    Other,
}

fn subject(win: &Win, own_pid: u32, hud: &HudMatch) -> Subject {
    if hud.is_hud(win, own_pid) {
        Subject::Hud
    } else if win.pid == Some(own_pid) {
        Subject::Own
    } else {
        Subject::Other
    }
}

/// `ready` needs an element that was positively read. Whether it takes text
/// is a separate answer (`takesText`), as on X11.
fn verdict(subject: Subject, field: Option<&FocusedElement>) -> &'static str {
    match (subject, field) {
        (Subject::Own, _) => "own_process",
        (Subject::Hud, _) | (Subject::Other, None) => "unreadable",
        (Subject::Other, Some(f)) if f.password => "secure",
        (Subject::Other, Some(f)) if f.terminal => "terminal",
        (Subject::Other, Some(f)) if f.element_id.is_empty() => "unreadable",
        // Only the start of it was read: a paste would replace all of it.
        (Subject::Other, Some(f)) if f.selection.as_ref().is_some_and(|s| s.truncated) => {
            "unreadable"
        }
        (Subject::Other, Some(_)) => "ready",
    }
}

/// Would a word typed after `before` run into it? Not after white space, an
/// opening bracket or quote, or a joining character.
fn needs_leading_space(before: &str) -> bool {
    const OPENERS: &str =
        "([{</\\@#$_-\u{ab}\u{201c}\u{201e}\u{2018}\u{201a}\u{bf}\u{a1}\u{2013}\u{2014}\u{fffc}";
    before
        .chars()
        .last()
        .is_some_and(|c| !c.is_whitespace() && !OPENERS.contains(c))
}

/// Logical to physical px, with the scale of the window's own output.
fn physical(r: Rect, scale: f64) -> Value {
    let s = |n: i32| (f64::from(n) * scale).round() as i64;
    json!({"x": s(r.x), "y": s(r.y), "width": s(r.width), "height": s(r.height)})
}

fn no_window() -> Value {
    nothing("no_window")
}

/// The answer before `activate`: there is most likely a window, but nobody
/// looked.
pub fn not_looked() -> Value {
    nothing("unreadable")
}

fn nothing(verdict: &str) -> Value {
    json!({
        "verdict": verdict, "hwnd": 0, "pid": 0, "exe": "", "bundleId": "",
        "appName": "", "elementId": "", "takesText": false, "window": null
    })
}

fn build(
    win: &Win,
    process: &Process,
    name: &str,
    subject: Subject,
    field: Option<&FocusedElement>,
) -> Value {
    let verdict = verdict(subject, field);
    let mut out = Map::new();
    let mut put = |k: &str, v: Value| {
        out.insert(k.to_owned(), v);
    };
    put("verdict", json!(verdict));
    put("hwnd", json!(win.id));
    put("pid", json!(win.pid.unwrap_or(0)));
    put("exe", json!(process.exe()));
    put("bundleId", json!(bundle_id(win, process)));
    put("appName", json!(name));
    // Upstream matches its "excluded apps" against the full path, and treats
    // a missing one as excluded.
    if let Some(p) = &process.path {
        put("listedId", json!(p));
    }
    put(
        "window",
        win.rect.map_or(Value::Null, |r| physical(r, win.scale)),
    );
    put("scale", json!(win.scale));
    let field = field.filter(|_| subject == Subject::Other);
    put(
        "elementId",
        json!(field.map_or("", |f| f.element_id.as_str())),
    );
    put(
        "takesText",
        json!(verdict == "ready" && field.is_some_and(|f| f.takes_text)),
    );
    if let Some(f) = field.filter(|_| verdict != "secure") {
        if let Some(s) = f.selection.as_ref().filter(|s| !s.truncated) {
            put("selection", json!(s.text));
        }
        if let Some(b) = &f.before_caret {
            put("needsLeadingSpace", json!(needs_leading_space(b)));
        }
        // Toolkits do not know where their window is on Wayland; the
        // compositor does.
        if let (Some(c), Some(origin)) = (f.caret_window, win.content.or(win.rect)) {
            let global = Rect {
                x: origin.x.saturating_add(c.x),
                y: origin.y.saturating_add(c.y),
                width: c.width,
                height: c.height,
            };
            put("caret", physical(global, win.scale));
        }
    }
    Value::Object(out)
}

fn describe(win: &Win, subject: Subject, field: Option<&FocusedElement>) -> Value {
    let process = win.pid.map(Process::read).unwrap_or_default();
    let name = app_name(win, &process.exe());
    build(win, &process, &name, subject, field)
}

/// The accessibility request for the focused field of `win`. `None` without a
/// pid: "the active application" could be another one.
fn field_request(win: &Win, limit: Duration) -> Option<FocusRequest> {
    Some(FocusRequest {
        pid: Some(win.pid?),
        title: Some(win.title.clone()),
        deadline_ms: Some(limit.as_millis() as u64),
    })
}

/// The accessibility request for whatever has focus right now.
pub fn focused_request(windows: &dyn Windows) -> Option<FocusRequest> {
    field_request(&windows.focused().ok()??, FIELD_BUDGET)
}

/// The last look before a paste, with the time it may take. An app that does not
/// answer was judged by the probe before; nothing new is known then.
const LAST_LOOK: Duration = Duration::from_millis(300);

/// Does a password field of `win` have the keyboard right now? Only a positive
/// answer counts.
pub fn is_password(win: &Win) -> bool {
    let Some(req) = field_request(win, LAST_LOOK) else {
        return false;
    };
    matches!(cu_atspi::blocking::focused(&req), FocusOutcome::Focused(f) if f.password)
}

fn read_field(win: &Win, limit: Duration) -> Option<Box<FocusedElement>> {
    match cu_atspi::blocking::focused(&field_request(win, limit)?) {
        FocusOutcome::Focused(f) => Some(f),
        FocusOutcome::NotAccessible { reason } | FocusOutcome::Unknown { reason } => {
            super::log(format!("probe: {}: {reason}", win.app_id));
            None
        }
    }
}

/// One answer.
struct Look {
    answer: Value,
    /// The application was asked for its field and did not tell.
    unread: bool,
}

/// `look`, and once more when the accessibility switch was off as the hold
/// began: the app may not have answered because of that. Never worse than the
/// first look alone: the second one has to fit into what is left of
/// [`PROBE_BUDGET`], and without its answer the first one counts.
fn look_twice(
    started: Instant,
    holds: &Holds,
    look: impl Fn() -> anyhow::Result<Look> + Send + 'static,
) -> anyhow::Result<Value> {
    let first = look()?;
    // The second look will take about as long as the first one did.
    let last_start = started + PROBE_BUDGET.saturating_sub(started.elapsed());
    if !first.unread || !holds.was_off(last_start) || Instant::now() > last_start {
        return Ok(first.answer);
    }
    // Questions about windows have limits of their own, which are longer.
    let left = PROBE_BUDGET.saturating_sub(started.elapsed());
    let second = super::with_deadline(left, move || look().ok());
    Ok(second.unwrap_or(first).answer)
}

/// `target`: the window the card belongs to (0: unknown). While the card has
/// the keyboard the answer is about that window: its identity is known, its
/// field is not (it has no focus), so the verdict is `unreadable`.
pub fn probe(
    windows: &Arc<dyn Windows>,
    own_pid: u32,
    hud: &HudMatch,
    target: u64,
    holds: &Holds,
) -> anyhow::Result<Value> {
    let started = Instant::now();
    let (windows, hud) = (windows.clone(), hud.clone());
    look_twice(started, holds, move || {
        look(&*windows, own_pid, &hud, target, started)
    })
}

fn look(
    windows: &dyn Windows,
    own_pid: u32,
    hud: &HudMatch,
    target: u64,
    started: Instant,
) -> anyhow::Result<Look> {
    let sure = |answer| {
        Ok(Look {
            answer,
            unread: false,
        })
    };
    let Some(mut win) = windows.focused()? else {
        return sure(no_window());
    };
    loop {
        let who = subject(&win, own_pid, hud);
        if who == Subject::Hud {
            let owner = windows.by_id(target)?.filter(|w| w.id != win.id);
            return sure(
                owner.map_or_else(no_window, |w| describe(&w, subject(&w, own_pid, hud), None)),
            );
        }
        let left = PROBE_BUDGET.saturating_sub(started.elapsed());
        let field = match who {
            Subject::Other => read_field(&win, FIELD_BUDGET.min(left)),
            _ => None,
        };
        let unread = who == Subject::Other && win.pid.is_some() && field.is_none();
        // Window and field must belong together: the focus may have moved
        // while the application answered.
        let Some(now) = windows.focused()? else {
            return sure(no_window());
        };
        let moved = now.id != win.id;
        win = now;
        if moved && started.elapsed() < PROBE_BUDGET / 3 {
            continue;
        }
        let field = field.filter(|_| !moved);
        return Ok(Look {
            answer: describe(&win, subject(&win, own_pid, hud), field.as_deref()),
            unread: unread && !moved,
        });
    }
}

/// Is the accessibility bus there at all (the `field` capability)?
pub fn field_available() -> bool {
    super::with_deadline(Duration::from_millis(1000), || {
        Some(cu_atspi::blocking::doctor().bus)
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win() -> Win {
        Win {
            id: 6,
            pid: Some(42),
            app_id: "org.xfce.mousepad".into(),
            instance: None,
            title: "Untitled 1 - Mousepad".into(),
            rect: Some(Rect {
                x: 100,
                y: 50,
                width: 640,
                height: 480,
            }),
            content: Some(Rect {
                x: 102,
                y: 52,
                width: 636,
                height: 476,
            }),
            scale: 1.5,
        }
    }

    fn hud() -> HudMatch {
        HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        }
    }

    fn process(path: Option<&str>, comm: &str) -> Process {
        Process {
            path: path.map(str::to_owned),
            comm: comm.into(),
        }
    }

    fn field() -> FocusedElement {
        FocusedElement {
            element_id: ":1.5:/org/a11y/atspi/accessible/9".into(),
            bus: ":1.5".into(),
            path: "/org/a11y/atspi/accessible/9".into(),
            app_name: "mousepad".into(),
            toolkit: None,
            window_title: String::new(),
            role: "text".into(),
            editable: true,
            read_only: false,
            multi_line: true,
            password: false,
            terminal: false,
            takes_text: true,
            character_count: Some(3),
            caret_offset: Some(3),
            selection: Some(cu_atspi::TextSelection {
                start: 0,
                end: 3,
                text: "abc".into(),
                truncated: false,
            }),
            before_caret: Some(String::new()),
            caret_window: Some(cu_atspi::Rect::new(10, 30, 1, 20)),
            caret_screen: None,
        }
    }

    /// A compositor with fixed windows; the first one has focus.
    struct Fixed(Vec<Win>);
    impl Windows for Fixed {
        fn focused(&self) -> anyhow::Result<Option<Win>> {
            Ok(self.0.first().cloned())
        }
        fn list(&self) -> anyhow::Result<Vec<Win>> {
            Ok(self.0.clone())
        }
        fn focus(&self, _: u64) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn verdicts() {
        let f = field();
        let secure = FocusedElement {
            password: true,
            ..f.clone()
        };
        let term = FocusedElement {
            terminal: true,
            ..f.clone()
        };
        let anonymous = FocusedElement {
            element_id: String::new(),
            ..f.clone()
        };
        assert_eq!(verdict(Subject::Other, Some(&f)), "ready");
        assert_eq!(verdict(Subject::Other, Some(&secure)), "secure");
        assert_eq!(verdict(Subject::Other, Some(&term)), "terminal");
        assert_eq!(verdict(Subject::Other, None), "unreadable");
        assert_eq!(verdict(Subject::Other, Some(&anonymous)), "unreadable");
        let mut cut = f.clone();
        cut.selection.as_mut().unwrap().truncated = true;
        assert_eq!(verdict(Subject::Other, Some(&cut)), "unreadable");
        let v = build(&win(), &process(None, "x"), "x", Subject::Other, Some(&cut));
        assert_eq!(v["takesText"], false);
        assert!(v.get("selection").is_none(), "{v}");
        assert_eq!(verdict(Subject::Own, Some(&f)), "own_process");
        assert_eq!(verdict(Subject::Hud, Some(&f)), "unreadable");
    }

    /// Looks that end like this, and how many there were.
    fn looks(holds: &Holds, started: Instant, turns: Vec<anyhow::Result<Look>>) -> (Value, usize) {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (n, turns) = (count.clone(), std::sync::Mutex::new(turns));
        let v = look_twice(started, holds, move || {
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            turns.lock().unwrap().remove(0)
        });
        (v.unwrap(), count.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn turn(answer: &str, unread: bool) -> anyhow::Result<Look> {
        Ok(Look {
            answer: json!(answer),
            unread,
        })
    }

    #[test]
    fn a_switch_that_was_off_gets_one_more_look() {
        let turns = || vec![turn("a", true), turn("b", true)];
        let h = Holds::found_it_off();
        assert_eq!(looks(&h, Instant::now(), turns()), (json!("b"), 2));
        assert_eq!(looks(&h, Instant::now(), turns()), (json!("a"), 1), "once");
    }

    #[test]
    fn the_second_look_never_costs_the_first_answer() {
        let off = Holds::found_it_off;
        let turns = || vec![turn("a", true), turn("b", true)];
        // More than half of the time is gone: a second one would not fit.
        let late = Instant::now().checked_sub(PROBE_BUDGET * 2 / 3).unwrap();
        assert_eq!(looks(&off(), late, turns()), (json!("a"), 1));
        let over = Instant::now().checked_sub(PROBE_BUDGET * 2).unwrap();
        assert_eq!(looks(&off(), over, turns()), (json!("a"), 1));
        let turns = vec![turn("a", true), Err(anyhow::anyhow!("no answer"))];
        assert_eq!(looks(&off(), Instant::now(), turns), (json!("a"), 2));
        // It hangs: the first answer comes in time.
        let started = Instant::now();
        let n = std::sync::atomic::AtomicUsize::new(0);
        let v = look_twice(started, &off(), move || {
            if n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                std::thread::sleep(PROBE_BUDGET * 3);
            }
            turn("a", true)
        });
        assert_eq!(v.unwrap(), "a");
        assert!(started.elapsed() < PROBE_BUDGET * 2);
    }

    /// The look at the switch hangs, and nobody waits for it.
    #[test]
    fn no_wait_when_no_field_was_asked() {
        let started = Instant::now();
        let turns = vec![turn("a", false), turn("b", false)];
        assert_eq!(looks(&Holds::hanging(), started, turns), (json!("a"), 1));
        assert!(started.elapsed() < PROBE_BUDGET / 2);
        // The card has the keyboard, or nobody knows whose window it is.
        let card = Win {
            pid: Some(42),
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
            ..win()
        };
        let owner = Win {
            id: 7,
            pid: Some(43),
            ..win()
        };
        let nobody = Win { pid: None, ..win() };
        for wins in [vec![card, owner], vec![nobody]] {
            let l = look(&Fixed(wins), 42, &hud(), 7, started).unwrap();
            assert_eq!(l.answer["verdict"], "unreadable");
            assert!(!l.unread);
        }
    }

    #[test]
    fn own_windows() {
        let main = Win {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude".into(),
            ..win()
        };
        let card = Win {
            id: 7,
            title: "Claude Quick write".into(),
            ..main.clone()
        };
        assert_eq!(subject(&main, 42, &hud()), Subject::Own);
        assert_eq!(subject(&card, 42, &hud()), Subject::Hud);
        // Another profile's Claude is another application.
        assert_eq!(subject(&main, 43, &hud()), Subject::Other);

        let ask = |wins: &[&Win], target| {
            let w: Arc<dyn Windows> = Arc::new(Fixed(wins.iter().map(|w| (*w).clone()).collect()));
            probe(&w, 42, &hud(), target, &Holds::default()).unwrap()
        };
        assert_eq!(ask(&[], 0)["verdict"], "no_window");
        assert_eq!(ask(&[&main], 0)["verdict"], "own_process");
        // The card has the keyboard: the answer is about its owner.
        let editor = Win {
            pid: Some(43),
            ..win()
        };
        let v = ask(&[&card, &editor], 6);
        assert_eq!(
            (&v["verdict"], &v["hwnd"]),
            (&json!("unreadable"), &json!(6))
        );
        assert_eq!(v["takesText"], false);
        let v = ask(&[&card, &main], main.id);
        assert_eq!(v["verdict"], "own_process");
        assert_eq!(ask(&[&card], 0)["verdict"], "no_window");
        assert_eq!(ask(&[&card], card.id)["verdict"], "no_window");
    }

    #[test]
    fn ready_probe() {
        let p = process(Some("/usr/bin/mousepad"), "mousepad");
        let v = build(&win(), &p, "Mousepad", Subject::Other, Some(&field()));
        assert_eq!(
            v,
            json!({
                "verdict": "ready", "hwnd": 6, "pid": 42, "exe": "mousepad",
                "bundleId": "mousepad:org.xfce.mousepad", "appName": "Mousepad",
                "listedId": "/usr/bin/mousepad", "scale": 1.5,
                "window": {"x": 150, "y": 75, "width": 960, "height": 720},
                "elementId": ":1.5:/org/a11y/atspi/accessible/9", "takesText": true,
                "selection": "abc", "needsLeadingSpace": false,
                "caret": {"x": 168, "y": 123, "width": 2, "height": 30}
            })
        );
    }

    #[test]
    fn unknown_parts_are_absent_and_nothing_leaks() {
        let p = process(None, "keepassxc");
        let v = build(&win(), &p, "KeePassXC", Subject::Other, None);
        assert_eq!(v["verdict"], "unreadable");
        assert_eq!(v["exe"], "keepassxc", "named although exe is not readable");
        assert_eq!(v["elementId"], "");
        assert_eq!(v["takesText"], false);
        for k in ["selection", "caret", "needsLeadingSpace", "listedId"] {
            assert!(v.get(k).is_none(), "{k}");
        }
        let secure = FocusedElement {
            password: true,
            ..field()
        };
        let v = build(&win(), &p, "x", Subject::Other, Some(&secure));
        assert_eq!(v["verdict"], "secure");
        assert_eq!(v["takesText"], false);
        assert!(v.get("selection").is_none() && v.get("caret").is_none());
    }

    #[test]
    fn process_names() {
        let id = |p: &Process| bundle_id(&win(), p);
        assert_eq!(
            id(&process(Some("/usr/bin/mousepad"), "mousepad")),
            "mousepad:org.xfce.mousepad"
        );
        // A wrapper: the app id's own name is a segment too.
        let konsole = Win {
            app_id: "org.kde.konsole".into(),
            ..win()
        };
        let p = process(Some("/usr/bin/bash"), "launch-it");
        assert_eq!(bundle_id(&konsole, &p), "launch-it:org.kde.konsole:konsole");
        // A script: the interpreter is the executable.
        let script = process(Some("/usr/bin/python3.13"), "terminator");
        assert_eq!(script.exe(), "python3.13");
        assert!(id(&script).starts_with("terminator:"));
        // comm holds 15 bytes only.
        let long = process(
            Some("/usr/libexec/gnome-terminal-server"),
            "gnome-terminal-",
        );
        assert!(id(&long).starts_with("gnome-terminal-server:"));
        let nix = process(
            Some("/nix/store/x-keepassxc/bin/.keepassxc-wrapped"),
            ".keepassxc-wrap",
        );
        assert_eq!(nix.exe(), "keepassxc");
        assert!(id(&nix).starts_with("keepassxc:"));
        // XWayland has the real pair.
        let x = Win {
            instance: Some("xterm".into()),
            app_id: "XTerm".into(),
            ..win()
        };
        let p = process(Some("/usr/bin/xterm"), "xterm");
        assert_eq!(bundle_id(&x, &p), "xterm:XTerm");
    }

    #[test]
    fn leading_space() {
        for yes in ["a", ".", "\u{fc}", "\"", ")"] {
            assert!(needs_leading_space(yes), "{yes}");
        }
        for no in ["", " ", "\n", "(", "/", "\u{fffc}"] {
            assert!(!needs_leading_space(no), "{no:?}");
        }
    }

    #[test]
    fn desktop_entry() {
        let d = std::env::temp_dir().join(format!("kwin-portal-bridge-qw-{}", std::process::id()));
        std::fs::create_dir_all(d.join("applications")).unwrap();
        std::fs::write(
            d.join("applications/org.x.app.desktop"),
            "[Desktop Entry]\nName[de]=Anders\nName=An App\n[Desktop Action new]\nName=New\n",
        )
        .unwrap();
        let dirs = [d.clone()];
        assert_eq!(
            desktop_entry_name("org.x.App", &dirs).as_deref(),
            Some("An App")
        );
        assert_eq!(desktop_entry_name("../x", &dirs), None);
        assert_eq!(desktop_entry_name("nope", &dirs), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
