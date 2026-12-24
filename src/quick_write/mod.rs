//! `quick-write`: the desktop side of Claude Desktop's Quick write
//! ("Dictate anywhere") on KDE Plasma Wayland, for one app run.
//!
//! JSON lines ([`proto`]), requests on stdin, events and responses on stdout,
//! diagnostics on stderr (never dictated or selected text). Threads:
//!
//! - main: key assignment, key swallowing, capabilities; never waits for KWin
//!   longer than the app waits for an answer;
//! - windows ([`desk`]): focus and the place of the card;
//! - holds ([`hold_keys`]): makes one stream of `hold` and `stray` of the key
//!   watcher and of the keys that KDE takes for Quick write;
//! - session and system bus ([`bus`]), the key watcher ([`keys`]), the portal
//!   session ([`portal`]), stdin, stdout, signals: one each;
//! - worker: requests that wait for other programs (probe, paste, clipboard,
//!   text), in the order they came;
//! - clipboard: serves the selection while this process owns it.
//!
//! A child that was only started is [`passive`]; `activate` brings up all of the
//! above, `deactivate` takes it down again.
//!
//! Ends on stdin EOF, `quit`, SIGTERM / SIGINT / SIGHUP, the death of
//! `--own-pid`, a panic or a closed stdout, and on each of them removes
//! everything it added to the desktop. After a SIGKILL its [`guard`] does.

mod bus;
mod clipboard;
mod conn;
mod desk;
pub mod guard;
// A copy of wlroots-bridge's module, whole: this bridge uses a part of it.
#[allow(dead_code)]
mod hold;
mod hold_keys;
mod keys;
mod layout;
mod lease;
mod passive;
mod portal;
mod probe;
// The protocol types all bridges share.
#[allow(dead_code)]
pub mod proto;
mod swallow;
mod windows;

use std::io::{BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use dbus::blocking::Connection;
use serde_json::{Value, json};

use self::bus::{BusMsg, Lock};
use self::clipboard::Clipboard;
use self::desk::{Desk, Job as DeskJob, Placement};
use self::guard::Guard;
use self::hold_keys::{HoldShortcuts, HoldTx, Holds, In};
use self::keys::{Eavesdrops, KeyMsg, Keys, Watcher, refuse_all};
use self::layout::Chord;
use self::lease::{Holds as HeldLease, Lease};
use self::portal::{Access, Paster};
use self::proto::{
    Caps, Event, FocusTarget, HoldKeys, HudAction, Request, Setup, SwallowKey, WireRect,
};
use self::swallow::{Kga, Swallow};
use self::windows::{HudMatch, KWinWindows, Windows};
use crate::abort_watch::connect_bounded;
use crate::kwin_script::Journal;

pub(crate) fn log(msg: impl std::fmt::Display) {
    // Not `eprintln!`: that panics when nobody reads stderr any more.
    if writeln!(std::io::stderr(), "kwin-portal-bridge quick-write: {msg}").is_err() {
        STDERR_GONE.store(true, Ordering::SeqCst);
    }
}

static STDERR_GONE: AtomicBool = AtomicBool::new(false);

/// Nobody reads stderr any more: the app is gone, like with a closed stdout.
fn output_gone() -> bool {
    STDERR_GONE.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct QuickWriteArgs {
    /// The app's main process: its windows are "own", and this process ends with it.
    #[arg(long)]
    pub own_pid: u32,
    /// Exact window title of the Quick write card.
    #[arg(long, allow_hyphen_values = true)]
    pub hud_title: String,
    /// Exact app id of the app's windows (profiles: `com.anthropic.Claude-<name>`).
    #[arg(long, default_value = "com.anthropic.Claude")]
    pub app_id: String,
    /// The x11-bridge binary; its `hold-watch` sees the hold keys.
    #[arg(long)]
    pub x11_bridge: Option<PathBuf>,
    /// Keep the desktop's accessibility switch on while this process runs, so
    /// that fields of Qt apps can be read; put back on exit.
    #[arg(long)]
    pub ax_lease: bool,
}

/// The command line without what this version does not know (one stderr line
/// each): a newer app must still get a working child.
pub fn known_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    const WITH_VALUE: [&str; 4] = ["--own-pid", "--hud-title", "--app-id", "--x11-bridge"];
    const PLAIN: [&str; 3] = ["--ax-lease", "--help", "-h"];
    let mut it = args.into_iter();
    // Program and subcommand.
    let mut out: Vec<_> = it.by_ref().take(2).collect();
    while let Some(a) = it.next() {
        let text = a.to_string_lossy().into_owned();
        let name = text.split('=').next().unwrap_or("");
        if PLAIN.contains(&text.as_str()) {
            out.push(a);
        } else if WITH_VALUE.contains(&name) {
            out.push(a);
            if !text.contains('=') {
                out.extend(it.next());
            }
        } else {
            log(format!("unknown argument {name:?} ignored"));
        }
    }
    out
}

/// How often the parent and KWin's settings are checked.
const TICK: Duration = Duration::from_millis(1000);
/// The loaded script's first message; without it KWin runs no scripts.
const SCRIPT_WAIT: Duration = Duration::from_millis(1500);
/// How long `ready` waits for the key watcher's first line.
const FIRST_WAIT: Duration = Duration::from_millis(1200);
const FLUSH_WAIT: Duration = Duration::from_millis(1000);
/// The app gives up a paste after 3 s and may have put the old clipboard back
/// by then: an older request must not press keys any more.
const PASTE_MAX_AGE: Duration = Duration::from_millis(2500);
/// How old a paste may get while a lost portal session is opened again; the
/// rest is for the checks and the keys.
const PASTE_WAIT: Duration = Duration::from_millis(1900);
/// An app that took longer to tell about its field: everything else is looked at
/// again before the keys.
const FIELD_SLOW: Duration = Duration::from_millis(100);
/// How long `setup-run` waits for the user's answer to the permission dialog;
/// the app waits 120 s.
const DIALOG_WAIT: Duration = Duration::from_secs(110);
/// How long the keys stay free for a recording (`pause-keys`) when nobody says
/// that it is over.
const PAUSE_AGE: Duration = Duration::from_secs(60);

enum Msg {
    Line(String, Instant),
    Eof,
    Signal,
    /// From the threads of one activation; its number tells late messages of
    /// an earlier one apart.
    Own(u64, Own),
    Panicked,
    StdoutClosed,
}

enum Own {
    Bus(BusMsg),
    Key(KeyMsg),
    /// The portal session opened, failed or was closed.
    Access,
    /// The action of a `setup-run` ended: the request, done, and a sentence.
    SetupDone(Value, bool, String),
}

/// The sender of one activation.
#[derive(Clone)]
struct OwnTx {
    tx: Sender<Msg>,
    number: u64,
}

impl OwnTx {
    fn send(&self, m: Own) {
        let _ = self.tx.send(Msg::Own(self.number, m));
    }
}

/// Why the main loop ended.
#[derive(Debug, PartialEq)]
enum Exit {
    Asked,
    /// `deactivate`: the request to answer.
    Deactivate(Value),
    Failed(String),
}

pub(crate) fn with_deadline<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok().flatten()
}

// ------------------------------------------------------------------ output

/// Lines go through a queue and their own thread, so a reader that stalls
/// never blocks the main loop or the cleanup.
#[derive(Clone)]
struct Out(Sender<Line>);

enum Line {
    Json(Value),
    Flush(Sender<()>),
}

impl Out {
    fn start(on_closed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Line>();
        std::thread::Builder::new()
            .name("stdout".into())
            .spawn(move || {
                for line in rx {
                    match line {
                        Line::Json(v) => {
                            let mut out = std::io::stdout().lock();
                            if writeln!(out, "{v}").and_then(|()| out.flush()).is_err() {
                                on_closed();
                                return;
                            }
                        }
                        Line::Flush(done) => drop(done.send(())),
                    }
                }
            })?;
        Ok(Self(tx))
    }

    #[cfg(test)]
    fn for_tests() -> (Self, Receiver<Value>) {
        let (tx, lines) = mpsc::channel::<Line>();
        let (out, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for l in lines {
                match l {
                    Line::Json(v) => drop(out.send(v)),
                    Line::Flush(done) => drop(done.send(())),
                }
            }
        });
        (Self(tx), rx)
    }

    fn raw(&self, v: Value) {
        let _ = self.0.send(Line::Json(v));
    }

    fn event(&self, e: &Event) {
        self.raw(e.to_value());
    }

    fn respond(&self, id: &Value, r: Result<Value>) {
        let r = r.map_err(|e| format!("{e:#}"));
        self.raw(proto::response(id, &r));
    }

    fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.0.send(Line::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(FLUSH_WAIT);
        }
    }
}

// ----------------------------------------------------------------- process

/// Route SIGTERM, SIGINT and SIGHUP to a thread. Must run before any other
/// thread starts, so that all of them inherit the blocked mask.
fn watch_signals(tx: Sender<Msg>) -> std::io::Result<()> {
    // SAFETY: plain sigset calls on a local set.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        set
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut sig = 0;
            // SAFETY: waits for the blocked signals of `set`.
            while unsafe { libc::sigwait(&set, &mut sig) } == 0 {
                if tx.send(Msg::Signal).is_err() {
                    return;
                }
            }
        })?;
    Ok(())
}

/// Start time of a running process, to notice its end and a reused pid.
fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?;
    let start = fields.nth(18)?.parse().ok()?;
    (!matches!(state, "Z" | "X")).then_some(start)
}

// ------------------------------------------------------------------ worker

/// A request, its id and when it was read.
type Job = (Value, Request, Instant);

/// Requests that wait for other programs, one after the other.
struct Worker {
    windows: Arc<dyn Windows>,
    clipboard: ClipSlot,
    /// The keys that paste now; `Err`: not known, and nothing may be pressed.
    keys: Box<dyn Fn() -> Result<Chord> + Send>,
    /// Presses them, unless that would be after the given time.
    paste: Box<dyn Fn(Chord, Instant) -> Result<()> + Send>,
    /// Waits until keys can be pressed, at most until the given time.
    ready: Box<dyn Fn(Instant) -> Result<()> + Send>,
    /// Asked at the moment of the paste, not remembered from a message.
    lock: Box<dyn Fn() -> Lock + Send>,
    /// Does a password field of this window have the keyboard?
    secret: Box<dyn Fn(&windows::Win) -> bool + Send>,
    own_pid: u32,
    hud: HudMatch,
    target: Arc<AtomicU64>,
    holds: HeldLease,
}

/// The clipboard connection. A compositor that is slow while the session starts
/// gets another chance with the next request.
#[derive(Clone, Default)]
struct ClipSlot(Arc<std::sync::Mutex<Option<Arc<Clipboard>>>>);

impl ClipSlot {
    const START: Duration = Duration::from_millis(1000);

    fn get(&self) -> Result<Arc<Clipboard>> {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = &*slot {
            return Ok(c.clone());
        }
        let started = with_deadline(Self::START, || Some(Clipboard::start()))
            .unwrap_or_else(|| Err(anyhow!("the compositor did not answer in time")));
        match started {
            Ok(c) => Ok(slot.insert(Arc::new(c)).clone()),
            Err(e) => Err(e.context("no clipboard access")),
        }
    }

    fn is_open(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

impl Worker {
    fn clipboard(&self) -> Result<Arc<Clipboard>> {
        self.clipboard.get()
    }

    fn run(&self, req: Request, at: Instant) -> Result<Value> {
        Ok(match req {
            Request::Probe => {
                let target = self.target.load(Ordering::SeqCst);
                probe::probe(&self.windows, self.own_pid, &self.hud, target, &self.holds)?
            }
            Request::Paste { hwnd } => match self.paste(hwnd, at)? {
                None => json!({ "pasted": true }),
                Some(reason) => {
                    log(format!("paste: {reason}"));
                    json!({ "pasted": false, "reason": reason })
                }
            },
            Request::ClipRead => {
                let s = self.clipboard()?.read()?;
                let mut out = json!({ "items": s.items });
                if s.incomplete {
                    out["incomplete"] = true.into();
                }
                out
            }
            Request::ClipReadText => json!({ "text": self.clipboard()?.read_text()? }),
            Request::ClipHas { format } => json!({ "has": self.clipboard()?.has(&format)? }),
            Request::ClipWrite { items, markers } => {
                self.clipboard()?.write(&items, &markers)?;
                proto::empty()
            }
            Request::ClipClear => {
                self.clipboard()?.clear()?;
                proto::empty()
            }
            Request::ReadWindow { hwnd, pid } => self.read_window(hwnd, pid)?,
            Request::TrimSelection { text } => {
                if let Some(r) = probe::focused_request(&*self.windows)
                    && !cu_atspi::blocking::trim_selection(&r, &text)
                {
                    log("trim-selection: the selection was not changed");
                }
                proto::empty()
            }
            Request::LastResult { text, select } => {
                let hit = probe::focused_request(&*self.windows)
                    .is_some_and(|r| cu_atspi::blocking::text_before_caret(&r, &text, select));
                json!({ "match": hit })
            }
            _ => bail!("not a worker request"),
        })
    }

    /// Press the paste keys if `hwnd` has the keyboard. The checks come last, right
    /// before the keys, and the field last: the user can have moved on to a
    /// password field of the same window. An app that is slow to tell is asked once
    /// more; what happens while it is slow again is missed. `Some`: why nothing was
    /// pressed.
    fn paste(&self, hwnd: u64, at: Instant) -> Result<Option<String>> {
        let chord = match (self.keys)() {
            Ok(v) => v,
            Err(e) => return Ok(Some(format!("{e:#}, so no key is pressed"))),
        };
        if let Err(e) = (self.ready)(at + PASTE_WAIT) {
            return Ok(Some(format!("{e:#}")));
        }
        let mut looks = 2;
        let no = loop {
            let win = self.windows.focused()?.filter(|w| w.id == hwnd);
            let lock = (self.lock)();
            let Some(win) = win else {
                break "another window has the keyboard";
            };
            match lock {
                Lock::Locked => break "the screen is locked",
                Lock::Unknown => break "nobody says whether the screen is locked",
                Lock::Unlocked => {}
            }
            if at.elapsed() > PASTE_MAX_AGE {
                break "the request is too old";
            }
            if looks > 0 {
                looks -= 1;
                let asked = Instant::now();
                if (self.secret)(&win) {
                    break "a password field has the keyboard";
                }
                if asked.elapsed() > FIELD_SLOW {
                    // Everything can have changed meanwhile.
                    continue;
                }
            }
            (self.paste)(chord, at + PASTE_MAX_AGE)?;
            return Ok(None);
        };
        Ok(Some(no.to_owned()))
    }

    /// `null` unless `hwnd` is still a window of `pid` that the accessibility
    /// bus knows under the same title.
    fn read_window(&self, hwnd: u64, pid: Option<u32>) -> Result<Value> {
        let win = self
            .windows
            .by_id(hwnd)?
            .filter(|w| w.pid.is_some() && (pid.is_none() || pid == w.pid));
        let Some(win) = win else {
            return Ok(Value::Null);
        };
        let text = cu_atspi::blocking::window_text(&cu_atspi::FocusRequest {
            pid: win.pid,
            title: Some(win.title.clone()),
            deadline_ms: None,
        })
        .filter(|t| cu_atspi::window::same_title(&t.title, &win.title));
        Ok(text.map_or(Value::Null, |t| json!({"title": win.title, "text": t.text})))
    }
}

fn start_worker(worker: Worker, out: Out) -> std::io::Result<Sender<Job>> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("worker".into())
        .spawn(move || {
            for (id, req, at) in rx {
                out.respond(&id, worker.run(req, at));
            }
        })?;
    Ok(tx)
}

// ------------------------------------------------------------ capabilities

/// What the capabilities depend on; the same for `ready`, `recheck` and
/// `doctor`.
#[derive(Debug, Clone, PartialEq)]
struct Facts {
    eavesdrops: Eavesdrops,
    /// The session has an X display for the key watcher.
    display: bool,
    /// Why the key watcher does not work (`None`: it does, or is not tried).
    watcher_problem: Option<String>,
    clipboard: bool,
    field: bool,
    lease: bool,
    /// kglobalaccel is there to take keys away from applications.
    swallow: bool,
    /// Somebody says whether the screen is locked; without that no key is
    /// pressed for a paste.
    lock: bool,
    /// A key that KDE takes for Quick write serves a role.
    taken: bool,
    /// A role has a modifier for its key, or no keys were named yet.
    wants_modifier: bool,
    /// See [`letter_ends_a_hold`].
    letter_ends: bool,
    access: Access,
}

/// The least that makes the hold keys work, applied without a new login. What
/// the user is shown and what `setup-run` does are both made from these two.
const FORWARD: [&str; 8] = [
    "kwriteconfig6",
    "--file",
    "kwinrc",
    "--group",
    "Xwayland",
    "--key",
    "XwaylandEavesdrops",
    "Modifiers",
];
/// Service, object, interface and method that make KWin read its settings.
const RECONFIGURE: [&str; 4] = ["org.kde.KWin", "/KWin", "org.kde.KWin", "reconfigure"];

/// Ids of the setup steps.
const STEP_FORWARD: &str = "kde-forward-modifiers";
const STEP_PASTE: &str = "kde-allow-paste";
const STEP_XWAYLAND: &str = "kde-install-xwayland";

fn step(id: &str, unlocks: &'static str, text: &str, command: Option<String>, run: bool) -> Setup {
    Setup {
        id: id.to_owned(),
        text: text.to_owned(),
        command,
        run,
        r#for: vec![unlocks],
    }
}

fn forward_command() -> String {
    format!(
        "{} && busctl --user call {}",
        FORWARD.join(" "),
        RECONFIGURE.join(" ")
    )
}

/// The action of [`STEP_FORWARD`], only ever on the user's click: which keys
/// X11 apps get to see is a security choice. Returns whether it is done, and a
/// sentence.
fn forward_keys(
    now: impl Fn() -> Eavesdrops,
    write: impl FnOnce() -> Result<(), String>,
    reconfigure: impl FnOnce() -> bool,
) -> (bool, String) {
    let before = now();
    // More than the least is the user's own setting: it is not lowered.
    if before == Eavesdrops::None {
        if let Err(e) = write() {
            return (false, e);
        }
        if now() == Eavesdrops::None {
            let e = "KDE did not keep the setting. Your administrator may have locked it.";
            return (false, e.into());
        }
    }
    // Always: an earlier click may have changed the file and not reached KWin.
    if !reconfigure() {
        let e = "The setting is saved, but KDE did not answer. Log in again to use it.";
        return (false, e.into());
    }
    let done = if before == Eavesdrops::None {
        "Quick write now notices the key you hold."
    } else {
        "KDE already passes these keys."
    };
    (true, done.into())
}

fn write_forward() -> Result<(), String> {
    let run = || {
        Some(
            std::process::Command::new(FORWARD[0])
                .args(&FORWARD[1..])
                .stdin(std::process::Stdio::null())
                // stdout carries the protocol.
                .stdout(std::process::Stdio::null())
                .status(),
        )
    };
    match with_deadline(Duration::from_secs(3), run) {
        Some(Ok(s)) if s.success() => Ok(()),
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("The program {} is not installed.", FORWARD[0]))
        }
        _ => Err(format!("The program {} did not work.", FORWARD[0])),
    }
}

/// What the shown `busctl` call does, over our own connection: it works without
/// busctl too.
fn reconfigure() -> bool {
    let [service, path, iface, method] = RECONFIGURE;
    connect_bounded().is_ok_and(|c| {
        c.with_proxy(service, path, Duration::from_secs(3))
            .method_call::<(), _, _, _>(iface, method, ())
            .is_ok()
    })
}

fn install_xwayland() -> Setup {
    step(
        STEP_XWAYLAND,
        "keys",
        "Install XWayland and log in again, so that Quick write notices the key you hold.",
        None,
        false,
    )
}

fn caps(f: &Facts) -> Caps {
    let modifiers = f.eavesdrops != Eavesdrops::None && f.display && f.watcher_problem.is_none();
    let keys = modifiers || f.taken;
    let mut classes = Vec::new();
    if modifiers {
        classes.extend(["right-modifier", "left-modifier", "modifier-pair"].map(|c| (c, "shared")));
    }
    if f.swallow {
        classes.push(("function", "taken"));
    }
    let mut notes: Vec<&str> = Vec::new();
    let mut setup: Vec<Setup> = Vec::new();
    if f.taken && f.letter_ends {
        notes.push("Typing a letter while you hold a function key ends Quick write there instead of cancelling it.");
    }
    if f.taken {
        // KWin reports neither the key nor its release there (see `hold_keys`).
        notes.push("While a virtual machine or remote desktop window has the keyboard, a held function key may count as released.");
    }
    if !f.wants_modifier {
        // Nothing that the watcher could or could not see matters.
    } else if f.eavesdrops == Eavesdrops::None {
        setup.push(step(
            STEP_FORWARD,
            "keys",
            "Let KDE pass Ctrl, Shift and Alt to X11 apps, so that Quick write notices the key you hold.",
            Some(forward_command()),
            true,
        ));
    } else if !f.display {
        setup.push(install_xwayland());
    } else if f.watcher_problem.is_some() {
        notes.push("The Quick write keys do not work because a helper program did not start.");
    } else {
        match f.eavesdrops {
            Eavesdrops::Modifiers => notes.push(
                "Pressing another key while you hold a Quick write key does not cancel it.",
            ),
            Eavesdrops::Combinations => notes.push(
                "Typing a letter cancels Quick write with Right Ctrl, but not with Right Shift, and with Right Alt only if it is not AltGr.",
            ),
            Eavesdrops::None | Eavesdrops::All => {}
        }
        // KWin does not tell XWayland about a release under the lock, and
        // XWayland reports no press of a key that it takes for pressed: there
        // is nothing to see before that key goes up once (measured).
        notes.push(
            "If the screen locks while you hold a Quick write key, the first hold after unlocking does nothing.",
        );
    }
    match f.access {
        Access::Denied | Access::Closed | Access::Failed(_) => setup.push(step(
            STEP_PASTE,
            "paste",
            "Allow the keyboard control KDE asks for, so that Quick write can type for you.",
            None,
            true,
        )),
        Access::Missing => {
            notes.push("Quick write cannot type for you because KDE offers no keyboard control.");
        }
        Access::Unknown | Access::Starting | Access::Ready => {}
    }
    if matches!(f.access, Access::Unknown | Access::Starting | Access::Ready) {
        notes.push("KDE shows a short remote control notice each time Quick write starts.");
    }
    if !f.lock {
        notes.push(
            "Quick write cannot type for you because KDE does not say whether the screen is locked.",
        );
    }
    if f.lease {
        notes.push("KDE's accessibility support is on while Quick write runs.");
    }
    notes.push("The Quick write bar is not visible above a fullscreen window.");
    Caps {
        keys: if keys { "modifier" } else { "none" },
        stray: f.taken || modifiers && f.eavesdrops != Eavesdrops::Modifiers,
        swallow: f.swallow,
        clipboard: f.clipboard,
        hud: "managed",
        hud_over_fullscreen: false,
        window: true,
        field: f.field,
        hold_keys: HoldKeys::new(&classes),
        notes: notes.into_iter().map(str::to_owned).collect(),
        setup,
        paste: if f.lock || f.access != Access::Ready {
            f.access.as_str()
        } else {
            "failed"
        },
    }
}

fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
}

// --------------------------------------------------------------- main loop

struct App {
    conn: Connection,
    windows: Arc<KWinWindows>,
    swallow: Swallow<Kga>,
    watcher: Option<Watcher>,
    /// The hold keys that KDE takes for Quick write.
    shortcuts: HoldShortcuts<Kga>,
    holds: Holds,
    /// A new hold key is being recorded, at most until then.
    paused: Option<Instant>,
    /// The last `set-keys`, and what the app knows became of it.
    keys: Option<Keys>,
    told: Value,
    paster: Paster,
    out: Out,
    /// For the threads of `setup-run`.
    tx: OwnTx,
    worker: Sender<Job>,
    desk: desk::Handle,
    guard: Guard,
    own_pid: u32,
    own_start: Option<u64>,
    hud: HudMatch,
    clipboard: ClipSlot,
    lease: bool,
    /// kglobalaccel is there.
    has_kga: bool,
    /// See [`Facts::lock`]; as the last look found it.
    lock: Arc<AtomicBool>,
    /// Last `active` line.
    active: Option<(u64, bool)>,
    /// The card's owner, else the last window that had focus; for the worker.
    target: Arc<AtomicU64>,
    placement: Option<Placement>,
    /// A `setup-run` that waits for the permission dialog.
    waiting_access: Option<(Value, Instant)>,
    swallow_notes: Vec<String>,
    /// Last capabilities that were sent.
    caps: Caps,
}

impl App {
    fn problem(&self, msg: impl Into<String>) {
        self.out.event(&Event::Error { msg: msg.into() });
    }

    // ------------------------------------------------------------- keys

    /// The `set-keys` request.
    fn set_keys(&mut self, keys: Keys) -> Value {
        self.keys = Some(keys);
        self.end_pause();
        self.apply_keys()
    }

    /// Take the keys that were asked for last, also those that were refused
    /// then. The `set-keys` answer.
    fn apply_keys(&mut self) -> Value {
        arm_keys(self.watcher.as_ref(), START_WAIT);
        if let Some(keys) = &self.keys {
            let (taken, watched) = hold_keys::split(&hold_keys::read(keys.roles()));
            self.shortcuts.set(taken);
            if let Some(w) = &self.watcher {
                // Also remembered, for the moment the keys work again.
                w.set_keys(keys.only(|r| watched.contains_key(&r)));
            }
        }
        self.tell_holds();
        self.told = self.keys_now();
        self.told.clone()
    }

    /// The `set-keys` answer as of now: what works, not what was asked for.
    fn keys_now(&self) -> Value {
        let Some(keys) = &self.keys else {
            return json!({"bound": [], "refused": {}});
        };
        let mut report = hold_keys::read(keys.roles());
        let (_, watched) = hold_keys::split(&report);
        for (role, why) in self.shortcuts.refusals() {
            report.insert(role, Err(why));
        }
        let keys = keys.only(|r| watched.contains_key(&r));
        let answer = match &self.watcher {
            None => refuse_all(&keys, "no key watcher was given"),
            Some(_) if Eavesdrops::current() == Eavesdrops::None => {
                refuse_all(&keys, "KDE is set to never pass keys to X11 apps")
            }
            Some(_) if !has_display() => refuse_all(&keys, "this session has no XWayland"),
            Some(w) => w.current(&keys),
        };
        for role in watched.into_keys() {
            if let Some(why) = answer["refused"][role.as_str()].as_str() {
                report.insert(role, Err(why.to_owned().into()));
            }
        }
        hold_keys::answer(&report)
    }

    /// The keys that KDE takes can have changed.
    fn tell_holds(&self) {
        self.holds.tx().send(In::Roles(self.shortcuts.serves()));
    }

    /// `pause-keys`: while a new key is recorded the app has to see every key,
    /// and none may start a dictation.
    fn pause_keys(&mut self, on: bool) -> Result<Value> {
        if !on {
            self.end_pause();
            return Ok(proto::empty());
        }
        self.paused = Some(Instant::now() + PAUSE_AGE);
        if let Some(w) = &self.watcher {
            w.lend(true);
        }
        // What fails here is tried again with every tick.
        let holds = self.shortcuts.suspend(true);
        self.holds.tx().send(In::Reset);
        let swallow = self.swallow.suspend(true);
        self.release_swallowed();
        holds.and(swallow)?;
        Ok(proto::empty())
    }

    /// Everything as it was asked for.
    fn end_pause(&mut self) {
        if self.paused.take().is_none() {
            return;
        }
        let taken = self.shortcuts.suspend(false);
        if let Err(e) = taken.and(self.swallow.suspend(false)) {
            log(format!("the keys after a recording: {e:#}"));
        }
        self.tell_holds();
        if let Some(w) = &self.watcher {
            w.lend(false);
        }
    }

    // ----------------------------------------------------- capabilities

    fn facts(&self, field: bool) -> Facts {
        Facts {
            field,
            clipboard: self.clipboard.is_open(),
            lease: self.lease,
            swallow: self.has_kga,
            lock: self.lock.load(Ordering::SeqCst),
            taken: !self.shortcuts.serves().0.is_empty(),
            wants_modifier: self.keys.as_ref().is_none_or(Keys::want_modifier),
            ..key_facts(self.watcher.as_ref(), self.paster.access())
        }
    }

    /// Tell the app what changed without a request: the capabilities, and with
    /// them a key that was refused or came back since the last answer.
    fn update_caps(&mut self) {
        let (now, keys) = (caps(&self.facts(self.caps.field)), self.keys_now());
        if self.caps == now && self.told == keys {
            return;
        }
        let mut event = Event::Caps(now.clone()).to_value();
        if self.keys.is_some() {
            event["keys"] = keys.clone();
        }
        self.out.raw(event);
        (self.caps, self.told) = (now, keys);
    }

    /// `recheck`: also try again what failed.
    fn recheck(&mut self) -> Value {
        self.paster.retry();
        self.look_again()
    }

    /// Look at everything again and use what became possible.
    fn look_again(&mut self) -> Value {
        look_at_lock(&self.lock);
        self.has_kga = Kga::is_available(&self.conn);
        // A recording goes on: only the app knows when it is over.
        let keys = self.apply_keys();
        self.caps = caps(&self.facts(probe::field_available()));
        json!({ "caps": self.caps, "keys": keys })
    }

    /// `setup-run`: the built-in action of an open step, on the user's click.
    fn setup_run(&mut self, id: Value, step: &str) {
        let (done, message) = match step {
            STEP_FORWARD => {
                // Off the main loop: it waits for a program and for KWin.
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let (done, message) =
                        forward_keys(Eavesdrops::current, write_forward, reconfigure);
                    tx.send(Own::SetupDone(id, done, message));
                });
                return;
            }
            STEP_PASTE if self.paster.access() == Access::Ready => {
                (true, "Quick write may already type for you.")
            }
            STEP_PASTE if self.waiting_access.is_some() => {
                (false, "KDE asks for your answer in a window.")
            }
            STEP_PASTE => {
                // Answered when the user has answered: the app may deactivate
                // right after, and that closes the dialog. `activate` may have
                // opened it already.
                if self.paster.access() != Access::Starting {
                    self.paster.reopen();
                }
                self.waiting_access = Some((id, Instant::now() + DIALOG_WAIT));
                return;
            }
            _ => {
                return self
                    .out
                    .respond(&id, Err(anyhow!("there is no such setup step")));
            }
        };
        self.setup_done(&id, done, message);
    }

    fn setup_done(&mut self, id: &Value, done: bool, message: &str) {
        // Not `recheck`: a dialog that just failed would open again.
        let mut answer = self.look_again();
        answer["done"] = done.into();
        answer["message"] = message.into();
        self.out.respond(id, Ok(answer));
    }

    /// Answer the `setup-run` that waits for the dialog, once there is one.
    fn settle_access(&mut self) {
        let Some((_, until)) = &self.waiting_access else {
            return;
        };
        let answer = access_answer(&self.paster.access(), Instant::now() >= *until);
        if let Some((done, message)) = answer
            && let Some((id, _)) = self.waiting_access.take()
        {
            self.setup_done(&id, done, message);
        }
    }

    // ------------------------------------------------------------ focus

    fn set_active(&mut self, now: (u64, bool)) {
        self.windows.set_active(now.0);
        if self.active != Some(now) {
            self.active = Some(now);
            if let (hwnd @ 1.., false) = now {
                self.target.store(hwnd, Ordering::SeqCst);
            }
            self.out.event(&Event::Active {
                hwnd: now.0,
                hud: now.1,
            });
        }
    }

    // ----------------------------------------------------------- events

    fn bus(&mut self, msg: BusMsg) -> Option<Exit> {
        match msg {
            BusMsg::Active(a) => {
                let id = if a.id.is_empty() {
                    0
                } else {
                    self.windows.id(&a.id)
                };
                self.set_active((id, a.hud));
            }
            BusMsg::Mapped => {
                // The script put it bottom centre on the active screen; an
                // owner or a rect can ask for another place.
                if let Some(p) = self.placement {
                    self.desk.send(DeskJob::Place(p, None));
                }
            }
            BusMsg::ScriptError(e) => log(format!("KWin script: {e}")),
            // They go straight to the arbiter.
            BusMsg::Hold(..) => {}
            BusMsg::Swallowed(key, down) => {
                if self.swallow.edge(key, down) {
                    self.out.event(&Event::Swallowed { key, down });
                }
            }
            BusMsg::Locked(locked) => {
                if let Some(w) = &self.watcher {
                    w.lock(locked);
                }
                if locked {
                    self.holds.tx().send(In::Reset);
                }
                self.out.event(&Event::Locked { locked });
            }
            BusMsg::KWinRestarted => {
                self.desk.send(DeskJob::LoadScript);
            }
            BusMsg::Keys(there) => {
                self.has_kga = there;
                self.swallow.forget();
                self.shortcuts.forget();
                self.holds.tx().send(In::Lost);
                self.release_swallowed();
                if there {
                    // Else with the next tick.
                    self.swallow.retry();
                    self.shortcuts.retry();
                    self.tell_holds();
                }
                self.update_caps();
            }
            BusMsg::Lost => return Some(Exit::Failed("the session bus is gone".into())),
        }
        None
    }

    // --------------------------------------------------------- requests

    fn swallow(&mut self, names: &[String]) -> Result<Value> {
        let mut keys: Vec<SwallowKey> = Vec::new();
        for n in names {
            match SwallowKey::parse(n) {
                Some(k) => keys.extend(k),
                None => bail!("a key that Quick write does not know"),
            }
        }
        let set = self.swallow.set(&keys);
        self.release_swallowed();
        let notes = set?;
        // Re-sent every 10 s: say it once.
        if notes != self.swallow_notes {
            for n in &notes {
                self.problem(n.clone());
            }
            self.swallow_notes = notes;
        }
        Ok(proto::empty())
    }

    /// The release of a key that was given back while it was pressed.
    fn release_swallowed(&mut self) {
        for key in self.swallow.let_go() {
            self.out.event(&Event::Swallowed { key, down: false });
        }
    }

    fn hud(
        &mut self,
        id: Value,
        at: Instant,
        action: HudAction,
        owner: Option<u64>,
        rect: Option<WireRect>,
    ) {
        match action {
            // The script is loaded from the start.
            HudAction::Prepare => {}
            // `clicks` needs nothing here: KWin honours the app's own
            // `setIgnoreMouseEvents`.
            HudAction::Show => {
                let p = Placement { owner, rect };
                self.placement = Some(p);
                if let Some(id) = owner {
                    self.target.store(id, Ordering::SeqCst);
                }
                return self.desk.send(DeskJob::Place(p, Some((id, at))));
            }
            HudAction::Hide => self.placement = None,
        }
        self.out.respond(&id, Ok(proto::empty()));
    }

    /// `Some`: `quit` or `deactivate`.
    fn request(&mut self, line: &str, at: Instant) -> Option<Exit> {
        let (id, req) = match proto::parse_request(line) {
            Ok(r) => r,
            Err((id, e)) => {
                if id.is_null() {
                    self.problem(e);
                } else {
                    self.out.respond(&id, Err(anyhow!(e)));
                }
                return None;
            }
        };
        let result = match req {
            Request::Quit => {
                self.out.respond(&id, Ok(proto::empty()));
                return Some(Exit::Asked);
            }
            // Active already: a fresh look.
            Request::Activate => Ok(self.recheck()),
            Request::Deactivate => return Some(Exit::Deactivate(id)),
            Request::SetKeys {
                talk,
                card,
                dictate,
            } => {
                let answer = self.set_keys(Keys {
                    talk,
                    card,
                    dictate,
                });
                // Whether there is a key at all can depend on which it is.
                self.update_caps();
                Ok(answer)
            }
            Request::PauseKeys { on } => self.pause_keys(on),
            Request::Recheck => Ok(self.recheck()),
            Request::SetupRun { step } => {
                // Without `step` the request's own id names it.
                let step = step.or_else(|| id.as_str().map(str::to_owned));
                self.setup_run(id, step.as_deref().unwrap_or_default());
                return None;
            }
            Request::Swallow { keys } => self.swallow(&keys),
            Request::SwallowOff => self.swallow(&[]),
            Request::Focus {
                target: Some(FocusTarget::Hud),
                ..
            } => {
                self.desk.send(DeskJob::FocusHud(id, at));
                return None;
            }
            Request::Focus { hwnd: Some(w), .. } => {
                self.desk.send(DeskJob::Focus(w, id, at));
                return None;
            }
            Request::Focus { .. } => Err(anyhow!("neither hwnd nor target")),
            Request::Hud {
                action,
                owner,
                rect,
                ..
            } => {
                self.hud(id, at, action, owner, rect);
                return None;
            }
            slow => {
                if let Err(e) = self.worker.send((id, slow, at)) {
                    self.out.respond(&e.0.0, Err(anyhow!("internal error")));
                }
                return None;
            }
        };
        self.out.respond(&id, result);
        None
    }

    /// `early`: what came during the start. It is older than everything in the
    /// channel and must be looked at first: a stale `locked` or `active` would
    /// otherwise replace a newer one.
    fn run(&mut self, early: Vec<Msg>, rx: &Receiver<Msg>) -> Exit {
        let mut inbox = Inbox::new(early, rx);
        // What a killed predecessor left.
        self.swallow.retry();
        self.shortcuts.retry();
        let mut next_tick = Instant::now() + TICK;
        let mut eavesdrops = Eavesdrops::current();
        loop {
            match inbox.next(next_tick) {
                Ok(Msg::Line(l, at)) => {
                    if let Some(exit) = self.request(&l, at) {
                        return exit;
                    }
                }
                Ok(Msg::Own(n, _)) if n != self.tx.number => {}
                Ok(Msg::Own(_, Own::Bus(m))) => {
                    if let Some(exit) = self.bus(m) {
                        return exit;
                    }
                }
                Ok(Msg::Own(_, Own::Key(KeyMsg::Error(e)))) => self.problem(e),
                // Holds go out from the watcher's own thread.
                Ok(Msg::Own(
                    _,
                    Own::Key(KeyMsg::Changed | KeyMsg::Other | KeyMsg::Event(_)) | Own::Access,
                )) => {
                    self.update_caps();
                    self.settle_access();
                }
                Ok(Msg::Own(_, Own::SetupDone(id, done, message))) => {
                    self.setup_done(&id, done, &message);
                }
                Ok(Msg::Eof | Msg::Signal | Msg::StdoutClosed)
                | Err(RecvTimeoutError::Disconnected) => {
                    return Exit::Asked;
                }
                Ok(Msg::Panicked) => return Exit::Failed("internal error".into()),
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if now >= next_tick {
                next_tick = now + TICK;
                if output_gone() || start_time(self.own_pid) != self.own_start {
                    return Exit::Asked;
                }
                self.settle_access();
                // It comes back with `BusMsg::Keys`.
                if self.has_kga {
                    self.swallow.retry();
                    self.shortcuts.retry();
                }
                if self.paused.is_some_and(|t| now >= t) {
                    self.end_pause();
                }
                if self.swallow.expire(now) {
                    self.release_swallowed();
                    self.problem("the app stopped asking for its keys: they are free again");
                }
                if self.guard.check() {
                    log("the guard was gone and is started again");
                }
                // The user changed KWin's setting.
                let setting = Eavesdrops::current();
                if setting != eavesdrops {
                    eavesdrops = setting;
                    arm_keys(self.watcher.as_ref(), START_WAIT);
                }
                // Whatever the retries, the end of a pause or a slow helper
                // changed.
                self.tell_holds();
                self.update_caps();
            }
        }
    }

    /// Remove everything from the desktop; each step whatever the others did.
    /// What fails here is tried again by the guard.
    fn shutdown(&mut self) {
        // The dialog is closed below. The user did not say no, so nothing is
        // remembered.
        if let Some((id, _)) = self.waiting_access.take() {
            let e = anyhow!("Quick write was turned off before the question was answered");
            self.out.respond(&id, Err(e));
        }
        if let Some(w) = &self.watcher {
            w.stop();
        }
        self.holds.stop();
        if let Err(e) = self.swallow.set(&[]) {
            log(format!("removing the key shortcuts: {e:#}"));
        }
        self.shortcuts.set(Default::default());
        // Before the unload: that thread loads the script when it is missing.
        if !self.desk.stop() {
            log("a question to KWin is still open");
        }
        if let Err(e) = windows::unload_script(&self.conn, &self.hud.app_id) {
            log(format!("removing the KWin script: {e:#}"));
        }
        if !self.paster.stop() {
            log("the portal session ends with this process");
        }
    }
}

/// What became of the permission dialog. `None`: it is still open.
fn access_answer(access: &Access, too_long: bool) -> Option<(bool, &'static str)> {
    Some(match access {
        Access::Unknown | Access::Starting if !too_long => return None,
        Access::Unknown | Access::Starting => {
            (false, "KDE still waits for your answer in a window.")
        }
        Access::Ready => (true, "Quick write may type for you now."),
        Access::Denied | Access::Closed => (false, "Quick write was not allowed to type."),
        Access::Failed(_) => (false, "KDE did not open the keyboard control. Try again."),
        Access::Missing => (false, "KDE offers no keyboard control."),
    })
}

/// The messages of the start, then the channel.
struct Inbox<'a> {
    early: std::vec::IntoIter<Msg>,
    rx: &'a Receiver<Msg>,
}

impl<'a> Inbox<'a> {
    fn new(early: Vec<Msg>, rx: &'a Receiver<Msg>) -> Self {
        Self {
            early: early.into_iter(),
            rx,
        }
    }

    fn next(&mut self, until: Instant) -> std::result::Result<Msg, RecvTimeoutError> {
        match self.early.next() {
            Some(m) => Ok(m),
            None => self
                .rx
                .recv_timeout(until.saturating_duration_since(Instant::now())),
        }
    }
}

/// How long the main loop waits for a starting key watcher.
const START_WAIT: Duration = Duration::from_millis(500);

/// Start or stop the watcher as KWin's setting asks for.
fn arm_keys(watcher: Option<&Watcher>, wait: Duration) {
    let Some(w) = watcher else { return };
    if Eavesdrops::current() == Eavesdrops::None || !has_display() {
        w.stop();
    } else {
        w.start(wait);
    }
}

/// Asks who knows the screen lock; the answer goes to [`Facts::lock`].
fn look_at_lock(known: &AtomicBool) -> Lock {
    let lock = bus::lock_now();
    known.store(lock != Lock::Unknown, Ordering::SeqCst);
    lock
}

fn key_facts(watcher: Option<&Watcher>, access: Access) -> Facts {
    Facts {
        eavesdrops: Eavesdrops::current(),
        display: has_display(),
        watcher_problem: match watcher {
            None => Some("no key watcher was given".into()),
            Some(w) => w.why_down(),
        },
        clipboard: false,
        field: false,
        lease: false,
        swallow: false,
        lock: true,
        taken: false,
        wants_modifier: true,
        letter_ends: letter_ends_a_hold(),
        access,
    }
}

// ------------------------------------------------------------------- start

/// Plasma version this bridge is made for.
const MIN_PLASMA: (u32, u32) = (6, 6);

/// From here on the end of a held global shortcut is the release of its own key.
/// Before, it is the release of any key.
const OWN_RELEASE: (u32, u32, u32) = (6, 8, 4);

/// `kwin 6.7.2` -> `(6, 7, 2)`.
fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let version = text.split_whitespace().last()?;
    let mut parts = version.split('.').map(|p| p.parse().ok());
    let (major, minor) = (parts.next()??, parts.next()??);
    Some((major, minor, parts.next().flatten().unwrap_or(0)))
}

/// Asked for once: it is another program that has to start.
fn plasma_version() -> Option<(u32, u32, u32)> {
    static VERSION: std::sync::OnceLock<Option<(u32, u32, u32)>> = std::sync::OnceLock::new();
    *VERSION.get_or_init(|| {
        with_deadline(Duration::from_millis(1000), || {
            let out = std::process::Command::new("kwin_wayland")
                .arg("--version")
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()?;
            parse_version(&String::from_utf8_lossy(&out.stdout))
        })
    })
}

/// Does a letter that is typed while a taken key is held end the hold, as if
/// the key had come up? An unknown version: say so.
fn letter_ends_a_hold() -> bool {
    plasma_version().is_none_or(|v| v < OWN_RELEASE)
}

/// Why this desktop cannot be served, in a sentence for users.
fn unsupported() -> Option<String> {
    if !crate::doctor::kde_wayland_session() {
        return Some("Quick write needs a KDE Plasma Wayland session here.".into());
    }
    if !has_display() {
        return Some("Quick write needs XWayland, which this session does not have.".into());
    }
    // An unknown version is tried.
    let old = plasma_version().filter(|(a, b, _)| (*a, *b) < MIN_PLASMA);
    old.map(|(a, b, _)| {
        let (min_a, min_b) = MIN_PLASMA;
        format!("Quick write needs KDE Plasma {min_a}.{min_b} or newer, this is {a}.{b}.")
    })
}

fn read_stdin(tx: &Sender<Msg>) {
    let mut input = BufReader::new(std::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(input.read_until(b'\n', &mut line), Ok(1..)) {
            let _ = tx.send(Msg::Eof);
            return;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if !text.is_empty() && tx.send(Msg::Line(text.to_owned(), Instant::now())).is_err() {
            return;
        }
    }
}

fn install_panic_hook(tx: Sender<Msg>) {
    let tx = std::sync::Mutex::new(tx);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev(info);
        // Also from another thread: a half-working process must clean up.
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(Msg::Panicked);
        }
    }));
}

fn connect() -> Result<Connection> {
    connect_bounded().map_err(|e| anyhow!("{e}"))
}

/// The bus side: listeners and the KWin script. Returns
/// once KWin runs the script, with the messages that came meanwhile.
fn start_desktop(
    args: &QuickWriteArgs,
    hud: &HudMatch,
    (tx, holds): (&OwnTx, HoldTx),
    rx: &Receiver<Msg>,
    early: &mut Vec<Msg>,
) -> Result<(Connection, bus::Listener)> {
    let conn = connect()?;
    let sink = std::sync::Mutex::new((tx.clone(), holds));
    let listener = bus::listen(
        &args.app_id,
        Arc::new(move |m| {
            let Ok(sink) = sink.lock() else { return };
            match m {
                // Straight on: a busy main loop must not delay a hold.
                BusMsg::Hold(role, edge) => return sink.1.send(In::Key(role, edge)),
                BusMsg::Swallowed(_, true) => sink.1.send(In::Shortcut),
                BusMsg::Active(ref a) if !a.hud => sink.1.send(In::Focus),
                _ => {}
            }
            sink.0.send(Own::Bus(m));
        }),
    )?;
    windows::load_script(&conn, hud, args.own_pid, &listener.name)?;
    // The script reports the active window first.
    let until = Instant::now() + SCRIPT_WAIT;
    loop {
        let m = rx.recv_timeout(until.saturating_duration_since(Instant::now()));
        let done = match &m {
            // Of an earlier activation.
            Ok(Msg::Own(n, _)) if *n != tx.number => continue,
            Ok(Msg::Own(_, Own::Bus(BusMsg::Active(_)))) => true,
            Ok(Msg::Eof | Msg::Signal | Msg::Panicked | Msg::StdoutClosed) => true,
            Ok(Msg::Own(_, Own::Bus(BusMsg::ScriptError(e)))) => {
                log(format!("KWin script: {e}"));
                false
            }
            Ok(_) => false,
            Err(_) => bail!("KWin does not run the Quick write script"),
        };
        early.extend(m);
        if done {
            return Ok((conn, listener));
        }
    }
}

/// The passive child's eyes.
struct Eyes<'a> {
    args: &'a QuickWriteArgs,
}

impl passive::Looker for Eyes<'_> {
    fn look(&self) -> Facts {
        passive::look(&self.args.app_id, self.args.x11_bridge.as_deref())
    }
}

/// The start failed: answer every request that came meanwhile. `Some`: the end
/// was among it.
fn turn_away(early: Vec<Msg>, out: &Out) -> Option<Exit> {
    let mut end = None;
    for m in early {
        match m {
            Msg::Line(l, _) => {
                let id = proto::parse_request(&l).map_or_else(|(id, _)| id, |(id, _)| id);
                out.respond(&id, Err(anyhow!("Quick write is not active")));
            }
            Msg::Eof | Msg::Signal | Msg::StdoutClosed => end = end.or(Some(Exit::Asked)),
            Msg::Panicked => end = Some(Exit::Failed("internal error".into())),
            Msg::Own(..) => {}
        }
    }
    end
}

/// Everything that `activate` brings up.
struct Active {
    app: App,
    early: Vec<Msg>,
    lease: Option<Lease>,
    listener: bus::Listener,
}

impl Active {
    /// Nothing stays behind on `Err`: the guard sees to it, and every request
    /// that came meanwhile is answered. An end that came meanwhile goes with
    /// the error.
    fn start(
        args: &QuickWriteArgs,
        hud: &HudMatch,
        (windows, journal): (Arc<KWinWindows>, Journal),
        out: &Out,
        (tx, rx): (OwnTx, &Receiver<Msg>),
        own_start: Option<u64>,
    ) -> std::result::Result<Self, (anyhow::Error, Option<Exit>)> {
        let mut early = Vec::new();
        let mut guard = Some(Guard::start(&args.app_id, journal).map_err(|e| (e, None))?);
        let parts = Self::bring_up(
            args,
            hud,
            windows,
            out,
            (tx, rx),
            own_start,
            &mut guard,
            &mut early,
        );
        match parts {
            Ok((app, lease, listener)) => Ok(Self {
                app,
                early,
                lease,
                listener,
            }),
            Err(e) => {
                if let Some(g) = guard {
                    g.finish();
                }
                Err((e, turn_away(early, out)))
            }
        }
    }

    /// Takes the guard at the very end, when nothing can fail any more.
    #[allow(clippy::too_many_arguments)]
    fn bring_up(
        args: &QuickWriteArgs,
        hud: &HudMatch,
        windows: Arc<KWinWindows>,
        out: &Out,
        (tx, rx): (OwnTx, &Receiver<Msg>),
        own_start: Option<u64>,
        guard: &mut Option<Guard>,
        early: &mut Vec<Msg>,
    ) -> Result<(App, Option<Lease>, bus::Listener)> {
        let lease_holds = HeldLease::default();
        let (events, begun) = (out.clone(), lease_holds.clone());
        let own_release = !letter_ends_a_hold();
        let holds = Holds::start(own_release, hold_keys::look, move |v| {
            if v["ev"] == "hold" && v["down"] == true {
                begun.begin();
            }
            events.raw(v);
        })?;
        let (conn, listener) = start_desktop(args, hud, (&tx, holds.tx()), rx, early)?;
        // The accessibility switch, the key watcher and the clipboard start
        // side by side: the app waits for the answer.
        let want_lease = args.ax_lease;
        let served = lease_holds.clone();
        let lease = std::thread::spawn(move || {
            let lease = want_lease.then(|| Lease::take(served));
            (lease, probe::field_available())
        });
        let sink = (holds.tx(), tx.clone());
        let watcher = args.x11_bridge.clone().map(|path| {
            let sink = std::sync::Mutex::new(sink);
            Watcher::new(
                path,
                Arc::new(move |m| {
                    let Ok(sink) = sink.lock() else { return };
                    match m {
                        KeyMsg::Event(v) => sink.0.send(In::Watcher(v)),
                        KeyMsg::Other => sink.0.send(In::Other),
                        m => sink.1.send(Own::Key(m)),
                    }
                }),
            )
        });
        if let Some(w) = &watcher {
            holds.tx().send(In::Link(Box::new(w.taken())));
        }
        let clipboard = ClipSlot::default();
        let slot = clipboard.clone();
        let clip = std::thread::spawn(move || {
            if let Err(e) = slot.get() {
                log(format!("{e:#}"));
            }
        });
        let known = Arc::new(AtomicBool::new(false));
        let lock = known.clone();
        let look = std::thread::spawn(move || look_at_lock(&lock));
        arm_keys(watcher.as_ref(), FIRST_WAIT);
        let _ = (clip.join(), look.join());
        let (lease, field) = lease.join().unwrap_or((None, false));
        let taken = lease.as_ref().is_some_and(|l| l.taken);
        let has_kga = Kga::is_available(&conn);
        let first = caps(&Facts {
            clipboard: clipboard.is_open(),
            field,
            lease: taken,
            swallow: has_kga,
            lock: known.load(Ordering::SeqCst),
            ..key_facts(watcher.as_ref(), portal::first_access(&args.app_id))
        });
        let target = Arc::new(AtomicU64::new(0));
        let changed = tx.clone();
        let paster = Paster::start(&args.app_id, move || changed.send(Own::Access))?;
        let worker = Worker {
            windows: windows.clone(),
            clipboard: clipboard.clone(),
            keys: Box::new(layout::paste_keys),
            paste: Box::new(paster.paster()),
            ready: Box::new(paster.ready()),
            lock: {
                let (known, tx) = (known.clone(), tx.clone());
                Box::new(move || {
                    let before = known.load(Ordering::SeqCst);
                    let lock = look_at_lock(&known);
                    if before != known.load(Ordering::SeqCst) {
                        // The capabilities follow.
                        tx.send(Own::Access);
                    }
                    lock
                })
            },
            secret: Box::new(probe::is_password),
            own_pid: args.own_pid,
            hud: hud.clone(),
            target: target.clone(),
            holds: lease_holds,
        };
        let (script, to) = (hud.clone(), listener.name.clone());
        let own_pid = args.own_pid;
        let app_id = args.app_id.clone();
        let desk = Desk {
            windows: windows.clone(),
            hud: hud.clone(),
            own_pid,
            out: out.clone(),
            ensure_script: Box::new(move || {
                windows::ensure_script(&connect()?, &script, own_pid, &to)
            }),
            unload_script: Box::new(move || {
                if let Err(e) = connect().and_then(|c| windows::unload_script(&c, &app_id)) {
                    log(format!("removing the KWin script: {e:#}"));
                }
            }),
        };
        let swallow = Swallow::new(Kga::new(connect()?, swallow::component(&args.app_id)));
        let shortcuts = Kga::new(connect()?, hold_keys::component(&args.app_id));
        let worker = start_worker(worker, out.clone())?;
        let desk = desk.start()?;
        let app = App {
            conn,
            windows,
            swallow,
            watcher,
            shortcuts: HoldShortcuts::new(shortcuts),
            holds,
            paused: None,
            keys: None,
            told: json!({"bound": [], "refused": {}}),
            paster,
            tx,
            worker,
            desk,
            guard: guard.take().context("no guard")?,
            out: out.clone(),
            own_pid,
            own_start,
            hud: hud.clone(),
            clipboard,
            lease: taken,
            has_kga,
            lock: known,
            active: None,
            target,
            placement: None,
            waiting_access: None,
            swallow_notes: Vec::new(),
            caps: first,
        };
        Ok((app, lease, listener))
    }

    fn run(&mut self, rx: &Receiver<Msg>) -> Exit {
        let early = std::mem::take(&mut self.early);
        let exit = catch_unwind(AssertUnwindSafe(|| self.app.run(early, rx)))
            .unwrap_or_else(|_| Exit::Failed("internal error".into()));
        if let Exit::Failed(msg) = &exit {
            self.app.problem(msg.clone());
        }
        exit
    }

    /// Take everything down again.
    fn stop(self) {
        let Self {
            mut app,
            lease,
            listener,
            ..
        } = self;
        if catch_unwind(AssertUnwindSafe(|| app.shutdown())).is_err() {
            log("the clean-up failed; the guard finishes it");
        }
        drop(lease);
        drop(listener);
        // The clipboard selection goes with the threads that serve it.
        let App { guard, .. } = app;
        guard.finish();
    }
}

fn serve(args: &QuickWriteArgs) -> Result<ExitCode> {
    let (tx, rx) = mpsc::channel::<Msg>();
    // First: every later thread inherits the signal mask.
    watch_signals(tx.clone())?;
    let closed = tx.clone();
    let out = Out::start(move || drop(closed.send(Msg::StdoutClosed)))?;
    install_panic_hook(tx.clone());
    let own_start = start_time(args.own_pid);
    if own_start.is_none() {
        bail!("process {} is not running", args.own_pid);
    }
    let stdin = tx.clone();
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || read_stdin(&stdin))?;
    if let Some(reason) = unsupported() {
        let setup = if has_display() {
            Vec::new()
        } else {
            vec![install_xwayland()]
        };
        out.event(&Event::Unavailable { reason, setup });
        out.flush();
        return Ok(ExitCode::SUCCESS);
    }
    if !passive::kwin_is_there() {
        out.event(&Event::Unavailable {
            reason: "KWin is not on the session bus.".into(),
            setup: Vec::new(),
        });
        out.flush();
        return Ok(ExitCode::SUCCESS);
    }
    let hud = HudMatch {
        app_id: args.app_id.clone(),
        title: args.hud_title.clone(),
    };
    let journal = Journal::default();
    // Kept, so that a window has the same number after another `activate`.
    let windows = Arc::new(KWinWindows::new(journal.clone()));
    let eyes = Eyes { args };
    out.event(&Event::Ready {
        desktop: "kde",
        caps: caps(&passive::Looker::look(&eyes)),
    });
    let mut number = 0;
    let exit = loop {
        let id = match passive::run(&rx, &out, &eyes, || start_time(args.own_pid) == own_start) {
            passive::Next::Activate(id) => id,
            passive::Next::End(exit) => break exit,
        };
        number += 1;
        let own = OwnTx {
            tx: tx.clone(),
            number,
        };
        let kwin = (windows.clone(), journal.clone());
        let started = Active::start(args, &hud, kwin, &out, (own, &rx), own_start);
        let mut active = match started {
            Ok(a) => a,
            Err((e, end)) => {
                out.respond(&id, Err(e));
                match end {
                    Some(exit) => break exit,
                    None => continue,
                }
            }
        };
        let keys = json!({"bound": [], "refused": {}});
        out.respond(&id, Ok(json!({"caps": active.app.caps, "keys": keys})));
        let exit = active.run(&rx);
        active.stop();
        match exit {
            Exit::Deactivate(id) => out.respond(&id, Ok(proto::empty())),
            exit => break exit,
        }
    };
    out.flush();
    Ok(match exit {
        Exit::Failed(_) => ExitCode::FAILURE,
        Exit::Asked | Exit::Deactivate(_) => ExitCode::SUCCESS,
    })
}

pub fn run(args: &QuickWriteArgs) -> ExitCode {
    serve(args).unwrap_or_else(|e| {
        log(format!("{e:#}"));
        ExitCode::FAILURE
    })
}

// ------------------------------------------------------------------ doctor

/// `doctor.quickWrite`: what `quick-write` could do here, without starting
/// anything. The key watcher is another program and is not tried.
pub fn doctor(kwin: bool, kga: bool, clipboard: bool, field: bool) -> Value {
    let reason =
        unsupported().or_else(|| (!kwin).then(|| "KWin is not on the session bus.".to_owned()));
    let available = reason.is_none();
    let c = caps(&Facts {
        eavesdrops: Eavesdrops::current(),
        display: has_display(),
        watcher_problem: None,
        clipboard,
        field,
        lease: false,
        swallow: kga,
        lock: true,
        taken: false,
        wants_modifier: true,
        letter_ends: letter_ends_a_hold(),
        access: Access::Unknown,
    });
    let mut out = json!({
        "available": available,
        "desktop": if crate::doctor::kde_wayland_session() { "kde" } else { "other" },
        "reason": reason,
        "keys": if available { c.keys } else { "none" },
        "stray": available && c.stray,
        "swallow": available && c.swallow,
        "clipboard": available && c.clipboard,
        "hud": if available { c.hud } else { "none" },
        "hudOverFullscreen": available && c.hud_over_fullscreen,
        "holdKeys": if available { c.hold_keys } else { HoldKeys::new(&[]) },
        "notes": if available { c.notes } else { Vec::new() },
    });
    if out["desktop"] == "kde" {
        out["setup"] = json!(c.setup);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::windows::Win;
    use super::*;

    fn facts() -> Facts {
        Facts {
            eavesdrops: Eavesdrops::Combinations,
            display: true,
            watcher_problem: None,
            clipboard: true,
            field: true,
            lease: false,
            swallow: true,
            lock: true,
            taken: false,
            wants_modifier: true,
            letter_ends: false,
            access: Access::Ready,
        }
    }

    #[test]
    fn capabilities_follow_the_facts() {
        let c = caps(&facts());
        assert_eq!((c.keys, c.stray, c.paste), ("modifier", true, "ready"));
        assert!(c.setup.is_empty(), "nothing is left for the user");

        let none = caps(&Facts {
            eavesdrops: Eavesdrops::None,
            watcher_problem: Some("stopped".into()),
            ..facts()
        });
        assert_eq!((none.keys, none.stray), ("none", false));
        assert_eq!(none.setup.len(), 1);
        let command = none.setup[0].command.as_deref().unwrap();
        assert_eq!(
            command,
            "kwriteconfig6 --file kwinrc --group Xwayland --key XwaylandEavesdrops Modifiers \
             && busctl --user call org.kde.KWin /KWin org.kde.KWin reconfigure"
        );
        assert_eq!(
            (none.setup[0].id.as_str(), none.setup[0].run),
            (STEP_FORWARD, true)
        );

        let some = caps(&Facts {
            eavesdrops: Eavesdrops::Modifiers,
            ..facts()
        });
        assert_eq!((some.keys, some.stray), ("modifier", false));

        let denied = caps(&Facts {
            access: Access::Denied,
            ..facts()
        });
        assert_eq!((denied.paste, denied.setup.len()), ("denied", 1));
        // Failed or lost: the user can try again. No such thing here: a note.
        let failed = caps(&Facts {
            access: Access::Failed("the portal was restarted".into()),
            ..facts()
        });
        assert_eq!((failed.paste, failed.setup.len()), ("failed", 1));
        assert_eq!(failed.setup[0].id, STEP_PASTE);
        assert_eq!(failed.setup[0].r#for, ["paste"]);
        let missing = caps(&Facts {
            access: Access::Missing,
            ..facts()
        });
        assert_eq!((missing.paste, missing.setup.len()), ("failed", 0));
        // Every paste would be refused: not "ready", and said so.
        let blind = caps(&Facts {
            lock: false,
            ..facts()
        });
        assert_eq!(blind.paste, "failed");
        assert!(blind.notes.iter().any(|n| n.contains("locked")));
        let bare = caps(&Facts {
            display: false,
            ..facts()
        });
        assert_eq!((bare.keys, bare.setup.len()), ("none", 1));
        let classes = |c: &Caps| c.hold_keys.classes.clone();
        assert_eq!(classes(&c).len(), 4);
        assert_eq!(classes(&c)["left-modifier"], "shared");
        assert_eq!(classes(&none), [("function", "taken")].into());
        // A function key needs nothing that the setting would change.
        let function = caps(&Facts {
            eavesdrops: Eavesdrops::None,
            taken: true,
            wants_modifier: false,
            letter_ends: true,
            ..facts()
        });
        assert_eq!((function.keys, function.setup.len()), ("modifier", 0));
        assert!(function.notes[0].contains("letter"), "{:?}", function.notes);
        // One of each kind: the other role still needs it.
        let mixed = caps(&Facts {
            eavesdrops: Eavesdrops::None,
            taken: true,
            ..facts()
        });
        assert_eq!((mixed.keys, mixed.setup.len()), ("modifier", 1));
        let lease = caps(&Facts {
            lease: true,
            ..facts()
        });
        assert_eq!(lease.notes.len(), c.notes.len() + 1);
    }

    #[test]
    fn everything_shown_to_users_is_a_short_sentence() {
        use Eavesdrops::*;
        for eavesdrops in [None, Modifiers, Combinations, All] {
            for (display, access, problem) in [
                (true, Access::Denied, Option::None),
                (false, Access::Failed("/home/x: boom".into()), Option::None),
                (true, Access::Missing, Option::None),
                (true, Access::Ready, Some("/home/x: boom".to_owned())),
            ] {
                let c = caps(&Facts {
                    eavesdrops,
                    display,
                    access,
                    watcher_problem: problem,
                    lease: true,
                    lock: false,
                    ..facts()
                });
                let steps = c.setup.iter().map(|s| &s.text);
                for text in c.notes.iter().chain(steps) {
                    assert!(text.ends_with('.') && text.len() < 125, "{text}");
                    assert!(!text.contains(['\u{2014}', '/']), "{text}");
                }
            }
        }
    }

    #[test]
    fn unknown_arguments_are_dropped() {
        let v = |l: &str| {
            l.split('|')
                .map(Into::into)
                .collect::<Vec<std::ffi::OsString>>()
        };
        assert_eq!(
            known_args(v(
                "kpb|quick-write|--own-pid|7|--new-thing|x|--hud-title|--odd title|--also=1|--app-id=a.b|--ax-lease|stray"
            )),
            v("kpb|quick-write|--own-pid|7|--hud-title|--odd title|--app-id=a.b|--ax-lease")
        );
    }

    const CTRL_V: Chord = Chord {
        modifier: 29,
        key: 47,
    };

    struct Focused(u64);
    impl Windows for Focused {
        fn focused(&self) -> Result<Option<Win>> {
            Ok(Some(Win {
                id: self.0,
                pid: Some(1),
                app_id: String::new(),
                instance: None,
                title: String::new(),
                rect: None,
                content: None,
                scale: 1.0,
            }))
        }
        fn list(&self) -> Result<Vec<Win>> {
            Ok(Vec::new())
        }
        fn focus(&self, _: u64) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn paste_only_into_the_right_window_in_time_and_unlocked() {
        let pressed = Arc::new(AtomicU64::new(0));
        let count = pressed.clone();
        let lock = Arc::new(std::sync::Mutex::new(Lock::Unlocked));
        let now_locked = lock.clone();
        let mut w = Worker {
            windows: Arc::new(Focused(4)),
            clipboard: ClipSlot::default(),
            keys: Box::new(|| Ok(CTRL_V)),
            paste: Box::new(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            ready: Box::new(|_| Ok(())),
            lock: Box::new(move || *now_locked.lock().unwrap()),
            secret: Box::new(|_| false),
            own_pid: 1,
            hud: HudMatch {
                app_id: String::new(),
                title: "x".into(),
            },
            target: Arc::default(),
            holds: HeldLease::default(),
        };
        let now = Instant::now();
        assert_eq!(w.paste(4, now).unwrap(), None);
        let refused = |w: &Worker, hwnd, at, why: &str| {
            let reason = w.paste(hwnd, at).unwrap().unwrap();
            assert!(reason.contains(why), "{reason}");
            let v = w.run(Request::Paste { hwnd }, at).unwrap();
            assert_eq!(
                (&v["pasted"], &v["reason"]),
                (&json!(false), &json!(reason))
            );
        };
        refused(&w, 5, now, "another window");
        let old = now.checked_sub(PASTE_MAX_AGE * 2).unwrap();
        refused(&w, 4, old, "too old");
        *lock.lock().unwrap() = Lock::Locked;
        refused(&w, 4, now, "is locked");
        *lock.lock().unwrap() = Lock::Unknown;
        refused(&w, 4, now, "nobody says");
        *lock.lock().unwrap() = Lock::Unlocked;
        w.secret = Box::new(|win| win.id == 4);
        refused(&w, 4, now, "password field");
        w.secret = Box::new(|_| false);
        w.ready = Box::new(|_| bail!("the keyboard permission is gone"));
        refused(&w, 4, now, "permission");
        w.keys = Box::new(|| bail!("the active keyboard layout has no key for V"));
        refused(&w, 4, now, "no key for V");
        assert_eq!(pressed.load(Ordering::SeqCst), 1);
    }

    /// The screen can be locked while a lost session is opened again, or while an
    /// app takes its time to tell about its field.
    #[test]
    fn the_lock_is_read_after_every_wait() {
        for (slow, last) in [
            (false, &["field", "press"][..]),
            (true, &["field", "lock", "field", "lock", "press"]),
        ] {
            let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
            let step = |s: &'static str| {
                let steps = steps.clone();
                move || steps.lock().unwrap().push(s)
            };
            let (key, ready, lock, press) =
                (step("key"), step("ready"), step("lock"), step("press"));
            let field = step("field");
            let w = Worker {
                windows: Arc::new(Focused(4)),
                clipboard: ClipSlot::default(),
                keys: Box::new(move || {
                    key();
                    Ok(CTRL_V)
                }),
                paste: Box::new(move |_, _| {
                    press();
                    Ok(())
                }),
                ready: Box::new(move |_| {
                    ready();
                    Ok(())
                }),
                lock: Box::new(move || {
                    lock();
                    Lock::Unlocked
                }),
                secret: Box::new(move |_| {
                    field();
                    if slow {
                        std::thread::sleep(FIELD_SLOW * 2);
                    }
                    false
                }),
                own_pid: 1,
                hud: HudMatch {
                    app_id: String::new(),
                    title: "x".into(),
                },
                target: Arc::default(),
                holds: HeldLease::default(),
            };
            assert_eq!(w.paste(4, Instant::now()).unwrap(), None);
            let all = steps.lock().unwrap();
            assert_eq!(all[..3], ["key", "ready", "lock"]);
            assert_eq!(all[3..], *last, "slow: {slow}");
        }
    }

    #[test]
    fn a_failed_start_answers_what_came_meanwhile_and_keeps_the_end() {
        let line = |l: &str| Msg::Line(l.to_owned(), Instant::now());
        let (out, answers) = Out::for_tests();
        let end = turn_away(
            vec![
                line(r#"{"id":1,"op":"probe"}"#),
                Msg::Own(1, Own::Access),
                line(r#"{"id":2,"op":"nonsense"}"#),
            ],
            &out,
        );
        assert_eq!(end, None);
        assert_eq!(turn_away(vec![Msg::Eof], &out), Some(Exit::Asked));
        out.flush();
        let ids: Vec<Value> = answers.try_iter().map(|v| v["id"].clone()).collect();
        assert_eq!(ids, [json!(1), json!(2)]);
    }

    fn drain(early: Vec<Msg>, queued: Vec<Msg>) -> Vec<BusMsg> {
        let (tx, rx) = mpsc::channel();
        for m in queued {
            tx.send(m).unwrap();
        }
        drop(tx);
        let mut inbox = Inbox::new(early, &rx);
        let mut out = Vec::new();
        while let Ok(Msg::Own(_, Own::Bus(m))) = inbox.next(Instant::now()) {
            out.push(m);
        }
        out
    }

    /// The last message wins in the main loop, so the newest must come last.
    #[test]
    fn messages_of_the_start_never_replace_newer_ones() {
        let active = |id: &str| {
            BusMsg::Active(windows::ActiveMsg {
                id: id.into(),
                hud: false,
            })
        };
        let bus = |m| Msg::Own(1, Own::Bus(m));
        let got = drain(
            vec![bus(BusMsg::Locked(false)), bus(active("{a}"))],
            vec![bus(active("{b}")), bus(BusMsg::Locked(true))],
        );
        assert_eq!(
            got,
            [
                BusMsg::Locked(false),
                active("{a}"),
                active("{b}"),
                BusMsg::Locked(true)
            ]
        );
    }

    #[test]
    fn forwarding_is_only_raised_and_always_applied() {
        use std::cell::Cell;
        let setting = Cell::new(Eavesdrops::None);
        let told = Cell::new(0);
        let write = || {
            setting.set(Eavesdrops::Modifiers);
            Ok(())
        };
        let tell = |ok| {
            told.set(told.get() + 1);
            ok
        };
        // Saved, but KWin was not reached: not done, and said so.
        let (done, text) = forward_keys(|| setting.get(), write, || tell(false));
        assert!(!done && text.contains("Log in again"), "{text}");
        // The next click reaches it.
        let never = || panic!("already written");
        let (done, _) = forward_keys(|| setting.get(), never, || tell(true));
        assert!(done);
        assert_eq!(told.get(), 2);
        // The user's own, wider setting stays.
        let all = || Eavesdrops::All;
        assert!(forward_keys(all, never, || tell(true)).0);
        // Locked by the administrator, or no such program.
        let locked = forward_keys(|| Eavesdrops::None, || Ok(()), || tell(true));
        assert!(!locked.0 && locked.1.contains("administrator"));
        let missing = || Err("The program x is not installed.".to_owned());
        assert!(!forward_keys(|| Eavesdrops::None, missing, || tell(true)).0);
    }

    #[test]
    fn plasma_versions() {
        assert_eq!(parse_version("kwin 6.7.2\n"), Some((6, 7, 2)));
        assert_eq!(parse_version("kwin 6.6"), Some((6, 6, 0)));
        assert!(parse_version("kwin 5.27.11").unwrap() < (6, 6, 0));
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn a_run_click_is_answered_with_what_the_user_did() {
        assert_eq!(access_answer(&Access::Starting, false), None, "still open");
        assert!(!access_answer(&Access::Starting, true).unwrap().0);
        assert!(access_answer(&Access::Ready, false).unwrap().0);
        assert!(access_answer(&Access::Ready, true).unwrap().0);
        for no in [
            Access::Denied,
            Access::Closed,
            Access::Failed("x".into()),
            Access::Missing,
        ] {
            assert!(!access_answer(&no, false).unwrap().0);
        }
    }

    #[test]
    fn start_times() {
        assert!(start_time(std::process::id()).is_some());
        assert_eq!(start_time(0), None);
    }
}
