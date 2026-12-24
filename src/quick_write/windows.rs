//! Windows as KWin scripting reports them, and the KWin script that stays
//! loaded while this process runs ([`ScriptGuard`]): it reports every change of
//! the active window and keeps the Quick write card (the HUD) above other
//! windows, out of the task bar, bottom centre and without keyboard focus.
//! None of this needs a portal session.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use dbus::blocking::Connection;
use serde::Deserialize;

use super::desk::{Desktop, Placement};
use crate::kwin::{js_string, render_script, run_json_script_within};
use crate::kwin_script::{self, Journal, KWin};
use crate::model::Rect;

/// Loading or unloading the script, all calls together.
const TIMEOUT: Duration = Duration::from_millis(1500);
/// One question to KWin.
const QUERY: Duration = Duration::from_millis(900);
/// Making a window active, the confirmation included. The app waits 2 s.
const ACTIVATE: Duration = Duration::from_millis(1500);

/// A window. Rects are global logical px.
#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    /// Non-zero, stable while the window lives, never reused in one run.
    pub id: u64,
    pub pid: Option<u32>,
    /// Wayland app id, or the X11 class.
    pub app_id: String,
    /// X11 only: `WM_CLASS` instance.
    pub instance: Option<String>,
    pub title: String,
    pub rect: Option<Rect>,
    /// The client's own area (decorations excluded).
    pub content: Option<Rect>,
    /// Scale of the window's output.
    pub scale: f64,
}

/// Which windows are Quick write's own card (the HUD).
#[derive(Debug, Clone)]
pub struct HudMatch {
    /// App id (XWayland: class), exact. Profiles differ here, not in the title.
    pub app_id: String,
    pub title: String,
}

impl HudMatch {
    pub fn is_hud(&self, w: &Win, own_pid: u32) -> bool {
        w.pid == Some(own_pid)
            && w.title == self.title
            // KWin lower-cases the class of X11 windows.
            && w.app_id.eq_ignore_ascii_case(&self.app_id)
    }
}

/// Window queries and focus; every call is bounded in time.
pub trait Windows: Send + Sync {
    /// The window with keyboard focus; `None` when nothing has it.
    fn focused(&self) -> Result<Option<Win>>;
    fn list(&self) -> Result<Vec<Win>>;
    fn focus(&self, id: u64) -> Result<()>;

    fn by_id(&self, id: u64) -> Result<Option<Win>> {
        Ok(self.list()?.into_iter().find(|w| w.id == id))
    }
}

/// KWin's window ids (UUIDs) as the protocol's numbers.
#[derive(Debug, Default)]
struct Ids {
    known: HashMap<String, u64>,
    last: u64,
}

impl Ids {
    fn id(&mut self, uuid: &str) -> u64 {
        if let Some(id) = self.known.get(uuid) {
            return *id;
        }
        self.last += 1;
        self.known.insert(uuid.to_owned(), self.last);
        self.last
    }

    fn uuid(&self, id: u64) -> Option<&str> {
        let mut all = self.known.iter();
        all.find(|(_, n)| **n == id).map(|(u, _)| u.as_str())
    }
}

/// One window as [`JS_COMMON`]'s `qwWindow` reports it.
#[derive(Debug, Clone, Deserialize)]
struct RawWin {
    id: String,
    active: bool,
    pid: Option<i64>,
    app_id: String,
    instance: String,
    title: String,
    x11: bool,
    rect: Rect,
    content: Option<Rect>,
    scale: f64,
}

pub struct KWinWindows {
    ids: Mutex<Ids>,
    /// The active window as the loaded script reported it last.
    active: AtomicU64,
    /// The guard knows the scripts of every question. While there is no guard
    /// (before `activate`) nothing is loaded and every question fails.
    journal: Journal,
}

impl KWinWindows {
    pub fn new(journal: Journal) -> Self {
        Self {
            ids: Mutex::default(),
            active: AtomicU64::new(0),
            journal,
        }
    }

    /// `script_body` runs with `TARGET` set and answers whether the window is there.
    fn activate(&self, id: u64, script_body: &str) -> Result<()> {
        let until = Instant::now() + ACTIVATE;
        let left = || until.saturating_duration_since(Instant::now());
        let target = js_string(&self.uuid(id)?)?;
        let script = |body: &str| format!("const TARGET = {target};\n{body}");
        if self.ask("claude-quick-write-focus", &script(script_body), left())? != "true" {
            bail!("window {id} is gone");
        }
        // KWin switches a moment later and the loaded script reports it.
        let soon = Instant::now() + Duration::from_millis(150);
        while Instant::now() < soon {
            if self.active.load(Ordering::SeqCst) == id {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // A dialog of the window may have got the focus instead.
        while !left().is_zero() {
            let body = script(JS_HAS_FOCUS);
            if self.ask("claude-quick-write-check", &body, left())? == "true" {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        bail!("KWin did not make window {id} active")
    }

    fn ask(&self, name: &str, script: &str, limit: Duration) -> Result<String> {
        run_json_script_within(name, script, limit, &self.journal)
    }

    pub fn set_active(&self, id: u64) {
        self.active.store(id, Ordering::SeqCst);
    }

    pub fn id(&self, uuid: &str) -> u64 {
        self.ids.lock().unwrap_or_else(|p| p.into_inner()).id(uuid)
    }

    fn uuid(&self, id: u64) -> Result<String> {
        let ids = self.ids.lock().unwrap_or_else(|p| p.into_inner());
        ids.uuid(id)
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("no window {id}"))
    }

    fn query(&self, only_active: bool) -> Result<Vec<(bool, Win)>> {
        let script = format!("const ONLY_ACTIVE = {only_active};\n{JS_COMMON}\n{JS_LIST}");
        let payload = self.ask("claude-quick-write-list", &script, QUERY)?;
        let raw: Vec<RawWin> =
            serde_json::from_str(&payload).context("failed to decode the window list")?;
        Ok(raw.into_iter().map(|r| (r.active, self.win(r))).collect())
    }

    fn win(&self, r: RawWin) -> Win {
        Win {
            id: self.id(&r.id),
            pid: r.pid.and_then(|p| u32::try_from(p).ok()).filter(|p| *p > 0),
            app_id: r.app_id,
            instance: r.x11.then_some(r.instance),
            title: r.title,
            rect: Some(r.rect),
            content: r.content,
            scale: if r.scale > 0.0 { r.scale } else { 1.0 },
        }
    }
}

impl Desktop for KWinWindows {
    /// Put the HUD in its place: `rect` (physical px), else bottom centre of
    /// the usable area of the owner's screen. Without an owner the screen of
    /// the active window, else the one with the pointer. No HUD window is no
    /// error: the loaded script places it when it appears.
    fn place(&self, hud: &HudMatch, own_pid: u32, p: Placement) -> Result<()> {
        let owner = p.owner.and_then(|id| self.uuid(id).ok());
        let rect = p
            .rect
            .map_or("null".to_owned(), |r| format!("[{}, {}]", r.x, r.y));
        let script = format!(
            "{}const OWNER = {};\nconst RECT = {rect};\n{JS_COMMON}\n{JS_HUD}\n{JS_PLACE}",
            hud_consts(hud, own_pid)?,
            js_string(&owner.unwrap_or_default())?,
        );
        self.ask("claude-quick-write-place", &script, ACTIVATE)?;
        Ok(())
    }

    fn focus_card(&self, id: u64) -> Result<()> {
        self.activate(id, &format!("{JS_GIVE}\n{JS_FOCUS}"))
    }
}

impl Windows for KWinWindows {
    fn focused(&self) -> Result<Option<Win>> {
        Ok(self.query(true)?.into_iter().next().map(|(_, w)| w))
    }

    fn list(&self) -> Result<Vec<Win>> {
        Ok(self.query(false)?.into_iter().map(|(_, w)| w).collect())
    }

    fn focus(&self, id: u64) -> Result<()> {
        self.activate(id, JS_FOCUS)
    }
}

// --------------------------------------------------------- loaded script

/// `active` of the loaded script.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ActiveMsg {
    /// Empty: no window is active.
    pub id: String,
    pub hud: bool,
}

/// The plugin name in KWin: fixed per app id, so a start can unload what a
/// killed predecessor left.
pub fn plugin_name(app_id: &str) -> String {
    format!("claude-quick-write-{app_id}")
}

fn kwin<'a>(conn: &'a Connection, file: &'a str) -> KWin<'a, impl Fn() -> Duration> {
    let until = Instant::now() + TIMEOUT;
    KWin {
        conn,
        file,
        timeout: move || {
            let left = until.saturating_duration_since(Instant::now());
            left.max(Duration::from_millis(50))
        },
    }
}

/// Remove the script. When KWin does not answer in time it still does it later.
pub fn unload_script(conn: &Connection, app_id: &str) -> Result<()> {
    kwin_script::remove(&kwin(conn, ""), &plugin_name(app_id))
}

/// Remove the short scripts that a killed process left (see [`Journal`]).
pub fn unload_short<'a>(
    conn: &Connection,
    names: impl IntoIterator<Item = &'a String>,
) -> Result<()> {
    let mut done = Ok(());
    for name in names {
        done = done.and(kwin_script::remove(&kwin(conn, ""), name));
    }
    done
}

/// Is the script there? Something else that uses KWin scripts can end it: KWin
/// gives the same number to several (see [`crate::kwin_script`]).
fn is_loaded(conn: &Connection, app_id: &str) -> Result<bool> {
    let (loaded,): (bool,) = conn
        .with_proxy("org.kde.KWin", "/Scripting", TIMEOUT)
        .method_call(
            "org.kde.kwin.Scripting",
            "isScriptLoaded",
            (plugin_name(app_id),),
        )
        .context("KWin isScriptLoaded")?;
    Ok(loaded)
}

/// Load the script unless it is there.
pub fn ensure_script(conn: &Connection, hud: &HudMatch, own_pid: u32, to: &str) -> Result<()> {
    if is_loaded(conn, &hud.app_id)? {
        return Ok(());
    }
    load_script(conn, hud, own_pid, to)
}

/// Load the script; it sends its messages to the bus name `to`. A script of
/// the same name (killed predecessor) is replaced.
pub fn load_script(conn: &Connection, hud: &HudMatch, own_pid: u32, to: &str) -> Result<()> {
    let body = format!(
        "{}{}{JS_COMMON}\n{JS_HUD}\n{JS_LOADED}",
        hud_consts(hud, own_pid)?,
        orphan_consts(&hud.app_id)?,
    );
    let mut file = tempfile::NamedTempFile::with_prefix("kwin-portal-bridge-")?;
    file.write_all(render_script(to, &body).as_bytes())?;
    let kwin = kwin(conn, file.path().to_str().context("temporary path")?);
    let name = plugin_name(&hud.app_id);
    kwin_script::remove(&kwin, &name)?;
    kwin_script::start(&kwin, &name)
}

fn hud_consts(hud: &HudMatch, own_pid: u32) -> Result<String> {
    Ok(format!(
        "const HUD_APP = {};\nconst HUD_TITLE = {};\nconst OWN_PID = {own_pid};\n",
        js_string(&hud.app_id.to_lowercase())?,
        js_string(&hud.title)?
    ))
}

/// What the loaded script needs to clean up when this process is gone.
fn orphan_consts(app_id: &str) -> Result<String> {
    Ok(format!(
        "const PLUGIN = {};\nconst KEYS = {{ {}: {}, {}: {} }};\n",
        js_string(&plugin_name(app_id))?,
        js_string(&super::swallow::component(app_id))?,
        serde_json::to_string(&super::swallow::actions())?,
        js_string(&super::hold_keys::component(app_id))?,
        serde_json::to_string(&super::hold_keys::actions())?,
    ))
}

/// Tells the loaded script that the next activation of this card was asked for.
/// The two scripts share nothing but the window, so `skipPager` says it; the
/// loaded script switches it on again.
const JS_GIVE: &str = r#"
workspace.windowList().filter((w) => String(w.internalId) === TARGET)
    .forEach((w) => { w.skipPager = false; });
"#;

const JS_FOCUS: &str = r#"
try {
    const target = workspace.windowList().find((w) => String(w.internalId) === TARGET);
    if (target) {
        workspace.activeWindow = target;
    }
    bridgeResult(!!target);
} catch (error) {
    bridgeError(String(error));
}
"#;

const JS_HAS_FOCUS: &str = r#"
try {
    let w = workspace.activeWindow;
    for (let i = 0; w && i < 8 && String(w.internalId) !== TARGET; i++) {
        w = w.transientFor;
    }
    bridgeResult(!!w && String(w.internalId) === TARGET);
} catch (error) {
    bridgeError(String(error));
}
"#;

const JS_COMMON: &str = r#"
// KWin numbers windows with equal captions: "Title <2>".
function qwTitle(w) {
    const plain = typeof w.captionNormal === "string" ? w.captionNormal : w.caption;
    return String(plain || "").replace(/ <\d+>\u200e?$/, "");
}
function qwAppId(w) {
    return String(w.resourceClass || w.desktopFileName || "");
}
"#;

const JS_LIST: &str = r#"
try {
    const list = ONLY_ACTIVE
        ? (workspace.activeWindow ? [workspace.activeWindow] : [])
        : workspace.windowList();
    bridgeResult(list.map((w) => ({
        id: String(w.internalId),
        active: workspace.activeWindow === w,
        pid: typeof w.pid === "number" ? w.pid : null,
        app_id: qwAppId(w),
        instance: String(w.resourceName || ""),
        title: qwTitle(w),
        x11: /X11Window|X11Client/.test(String(w)),
        rect: bridgeRect(w.frameGeometry),
        content: w.clientGeometry ? bridgeRect(w.clientGeometry) : null,
        scale: w.output && w.output.devicePixelRatio > 0 ? w.output.devicePixelRatio : 1
    })));
} catch (error) {
    bridgeError(String(error));
}
"#;

const JS_HUD: &str = r#"
function qwIsHud(w) {
    return !!w && w.pid === OWN_PID && qwTitle(w) === HUD_TITLE
        && (qwAppId(w).toLowerCase() === HUD_APP
            || String(w.desktopFileName || "").toLowerCase() === HUD_APP);
}
function qwPlace(hud, output, corner) {
    const g = hud.frameGeometry;
    let x, y;
    if (corner) {
        const s = output && output.devicePixelRatio > 0 ? output.devicePixelRatio : 1;
        x = Math.round(corner[0] / s);
        y = Math.round(corner[1] / s);
    } else {
        const a = workspace.clientArea(
            KWin.PlacementArea, output || workspace.activeScreen, workspace.currentDesktop);
        x = Math.round(a.x + (a.width - g.width) / 2);
        y = Math.round(a.y + a.height - g.height);
    }
    if (g.x !== x || g.y !== y) {
        hud.frameGeometry = { x: x, y: y, width: g.width, height: g.height };
    }
}
"#;

const JS_PLACE: &str = r#"
try {
    const all = workspace.windowList();
    const hud = all.find(qwIsHud);
    if (hud) {
        const owner = all.find((w) => String(w.internalId) === OWNER);
        const active = workspace.activeWindow;
        const on = owner || (active && !qwIsHud(active) ? active : null);
        qwPlace(hud, on ? on.output : null, RECT);
    }
    bridgeResult(!!hud);
} catch (error) {
    bridgeError(String(error));
}
"#;

const JS_LOADED: &str = r#"
// The window that had the keyboard before the card. Null: none had it.
let qwLast = null;
// Cards that were added; a new one is activated before that.
const qwCards = [];
function qwReport(w) {
    bridgeEmit("active", { id: w ? String(w.internalId) : "", hud: qwIsHud(w) });
}
// Giving the focus back must not bring a window up or switch the desktop or the
// activity.
function qwIsHere(w) {
    if (w && w.activities && w.activities.length > 0
        && w.activities.indexOf(workspace.currentActivity) === -1) {
        return false;
    }
    return !!w && !w.minimized && (w.onAllDesktops || !w.desktops || w.desktops.length === 0
        || w.desktops.some((d) => d === workspace.currentDesktop
            || (d && workspace.currentDesktop && d.id === workspace.currentDesktop.id)));
}

// kglobalaccel keeps the shortcuts of a program that was killed: Escape and
// Return would be dead in every app. This script outlives its program, so it
// looks after it while a card is up and shortly after. A hold key can be taken at
// any time, so it also looks whenever another window gets the keyboard.
let qwChecks = 0;
let qwTimer = null;
function qwCleanUp() {
    Object.keys(KEYS).forEach((component) => KEYS[component].forEach((action) =>
        callDBus("org.kde.kglobalaccel", "/kglobalaccel", "org.kde.KGlobalAccel",
            "unregister", component, action)));
    callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", PLUGIN);
}
function qwCheck() {
    if (qwCards.length === 0 && --qwChecks <= 0) {
        qwTimer.stop();
    }
    qwLook();
}
function qwLook() {
    callDBus("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "NameHasOwner", DBUS_DESTINATION, (alive) => {
            if (alive === false) {
                if (qwTimer) {
                    qwTimer.stop();
                }
                qwCleanUp();
            }
        });
}
function qwWatch() {
    qwChecks = 5;
    if (!qwTimer) {
        if (typeof QTimer === "undefined") {
            return;
        }
        qwTimer = new QTimer();
        qwTimer.interval = 2000;
        qwTimer.timeout.connect(qwCheck);
    }
    qwTimer.start();
}

// Other windows in the order in which they had the keyboard, the latest last.
const qwUsed = [];
function qwForget(w) {
    if (qwUsed.indexOf(w) !== -1) {
        qwUsed.splice(qwUsed.indexOf(w), 1);
    }
}
// Can it have the keyboard now? Not the card, and nothing that is closing. Any
// type: the desktop and the popups of panels have text fields too.
function qwCanTake(w) {
    return !!w && !w.deleted && !qwIsHud(w) && qwIsHere(w)
        && workspace.windowList().indexOf(w) !== -1;
}
// Who gets the keyboard instead of the card: the window that had it, else the
// one that was used last, else nobody.
function qwNext() {
    if (qwCanTake(qwLast)) {
        return qwLast;
    }
    // Only windows that a user would switch to: no panel, and no helper window
    // that nobody sees (Xwayland Video Bridge).
    const all = (workspace.stackingOrder || workspace.windowList()).filter((w) => qwCanTake(w)
        && (w.normalWindow || w.dialog) && !w.skipSwitcher && w.opacity !== 0
        && w.wantsInput !== false);
    // Never used since this script was loaded: the topmost. One that is kept
    // above the others (a video in a corner) only when there is nothing else.
    const rank = (w) => [w.keepAbove ? 0 : 1, qwUsed.indexOf(w), all.indexOf(w)];
    let best = null;
    all.forEach((w) => {
        const a = rank(w), b = best ? rank(best) : [-1];
        const n = a.findIndex((x, i) => x !== b[i]);
        if (n !== -1 && a[n] > b[n]) {
            best = w;
        }
    });
    return best;
}
// Cards that the app gave the keyboard once: a click brings it back.
const qwGiven = [];
// The window that had the keyboard is gone, and no other was activated since.
let qwOrphan = false;
// KWin also gives the keyboard to the card when the window under it closes or
// is minimised, and on any click. `skipPager` off: asked for, see JS_GIVE.
function qwMayKeep(w) {
    if (!w.skipPager) {
        w.skipPager = true;
        if (qwGiven.indexOf(w) === -1) {
            qwGiven.push(w);
        }
        return true;
    }
    return qwGiven.indexOf(w) !== -1 && !qwOrphan && (!qwLast || qwCanTake(qwLast));
}
function qwAdopt(w) {
    qwCards.push(w);
    qwWatch();
    // Asked for while it had the keyboard already.
    w.skipPagerChanged.connect(() => {
        if (!w.skipPager && workspace.activeWindow === w) {
            qwMayKeep(w);
        }
    });
}

workspace.windowActivated.connect((w) => {
    if (!qwIsHud(w)) {
        qwLast = w || null;
        qwOrphan = false;
        if (w) {
            qwForget(w);
            qwUsed.push(w);
        }
        qwReport(w);
        qwLook();
        return;
    }
    // Still being added: see below.
    if (qwCards.indexOf(w) === -1) {
        return;
    }
    if (!qwMayKeep(w)) {
        // Reported as an activation of its own.
        workspace.activeWindow = qwNext();
        if (workspace.activeWindow !== w) {
            return;
        }
    }
    qwReport(w);
});
workspace.windowRemoved.connect((w) => {
    qwForget(w);
    if (qwLast === w) {
        qwLast = null;
        qwOrphan = true;
    }
    const card = qwCards.indexOf(w);
    if (card !== -1) {
        qwCards.splice(card, 1);
        if (qwGiven.indexOf(w) !== -1) {
            qwGiven.splice(qwGiven.indexOf(w), 1);
        }
        qwWatch();
    }
});
workspace.windowAdded.connect((w) => {
    if (!qwIsHud(w)) {
        return;
    }
    w.keepAbove = true;
    w.skipTaskbar = true;
    w.skipPager = true;
    qwAdopt(w);
    w.skipSwitcher = true;
    const place = () => qwPlace(w, qwLast ? qwLast.output : null, null);
    place();
    // A card that grows keeps its place at the bottom.
    let size = [w.frameGeometry.width, w.frameGeometry.height];
    w.frameGeometryChanged.connect(() => {
        const g = w.frameGeometry;
        if (g.width !== size[0] || g.height !== size[1]) {
            size = [g.width, g.height];
            place();
        }
    });
    // Shown without focus: whoever had the keyboard keeps it, also nobody.
    if (workspace.activeWindow === w) {
        workspace.activeWindow = qwLast ? qwNext() : null;
        if (workspace.activeWindow === w) {
            qwReport(w);
        }
    }
    bridgeEmit("mapped", {});
});
workspace.windowList().filter(qwIsHud).forEach(qwAdopt);
qwLast = qwIsHud(workspace.activeWindow) ? null : workspace.activeWindow;
if (qwLast) {
    qwUsed.push(qwLast);
}
qwReport(workspace.activeWindow);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_never_reused() {
        let mut ids = Ids::default();
        let a = ids.id("{a}");
        let b = ids.id("{b}");
        assert_eq!((a, b, ids.id("{a}")), (1, 2, 1));
        assert_eq!(ids.uuid(2), Some("{b}"));
        assert_eq!(ids.uuid(0), None);
    }

    #[test]
    fn windows_decode() {
        let raw: Vec<RawWin> = serde_json::from_str(
            r#"[{"id":"{a}","active":true,"pid":7,"app_id":"org.kde.kwrite","instance":"kwrite",
                 "title":"t","x11":false,"rect":{"x":1,"y":2,"width":3,"height":4},
                 "content":null,"scale":1.5},
                {"id":"{b}","active":false,"pid":-1,"app_id":"","instance":"xterm",
                 "title":"","x11":true,"rect":{"x":0,"y":0,"width":3,"height":4},
                 "content":{"x":0,"y":0,"width":3,"height":4},"scale":0}]"#,
        )
        .unwrap();
        let w = KWinWindows::new(Journal::default());
        let list: Vec<Win> = raw.into_iter().map(|r| w.win(r)).collect();
        assert_eq!((list[0].id, list[0].pid), (1, Some(7)));
        assert_eq!(list[0].instance, None, "only X11 has one");
        assert_eq!((list[1].pid, list[1].scale), (None, 1.0));
        assert_eq!(list[1].instance.as_deref(), Some("xterm"));
    }

    #[test]
    fn hud_identity() {
        let m = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        let w = |app: &str, title: &str, pid| Win {
            id: 1,
            pid: Some(pid),
            app_id: app.into(),
            instance: None,
            title: title.into(),
            rect: None,
            content: None,
            scale: 1.0,
        };
        assert!(m.is_hud(&w("com.anthropic.Claude", "Claude Quick write", 7), 7));
        assert!(m.is_hud(&w("com.anthropic.claude", "Claude Quick write", 7), 7));
        // Another profile, the main window, another process.
        assert!(!m.is_hud(&w("com.anthropic.Claude-work", "Claude Quick write", 7), 7));
        assert!(!m.is_hud(&w("com.anthropic.Claude", "Claude", 7), 7));
        assert!(!m.is_hud(&w("com.anthropic.Claude", "Claude Quick write", 8), 7));
        let js = hud_consts(&m, 7).unwrap();
        assert!(js.contains(r#"HUD_APP = "com.anthropic.claude""#), "{js}");
        let odd = HudMatch {
            title: "a\"b\n".into(),
            ..m
        };
        assert!(hud_consts(&odd, 7).unwrap().contains(r#""a\"b\n""#));
        assert_eq!(plugin_name("x.y-z"), "claude-quick-write-x.y-z");
        let js = orphan_consts("x.y").unwrap();
        for part in [
            r#""claude-quick-write-x.y": ["#,
            r#""claude-quick-write-hold-x.y": ["_k_session:quick-write-hold-dictate""#,
            r#""_k_session:quick-write-escape""#,
            r#""_k_session:quick-write-pagedown""#,
        ] {
            assert!(js.contains(part), "{js}");
        }
    }

    /// A KWin of a few lines: activation, closing and the signals the script
    /// uses, in both orders in which a closing window can be reported.
    const KWIN_JS: &str = r#"
const DBUS_DESTINATION = ":1", log = [];
class Signal { constructor() { this.f = []; } connect(f) { this.f.push(f); } emit(...a) { this.f.forEach((f) => f(...a)); } }
function bridgeEmit(kind, m) { if (kind === "active") { log.push(m.id + (m.hud ? " card" : "")); } }
function callDBus() {}
class QTimer { constructor() { this.timeout = new Signal(); } start() {} stop() {} }
const KWin = { PlacementArea: 0 };
class W {
    constructor(id, o) {
        Object.assign(this, { internalId: id, caption: id, pid: 1, resourceClass: "app", normalWindow: true, desktops: [],
            frameGeometry: { x: 0, y: 0, width: 5, height: 5 }, skipPagerChanged: new Signal(), frameGeometryChanged: new Signal() }, o);
        this._skip = false;
    }
    get skipPager() { return this._skip; }
    set skipPager(v) { if (v !== this._skip) { this._skip = v; this.skipPagerChanged.emit(); } }
}
const workspace = {
    list: [], _active: null, currentDesktop: { id: 1 }, currentActivity: "one",
    windowActivated: new Signal(), windowAdded: new Signal(), windowRemoved: new Signal(),
    clientArea: () => ({ x: 0, y: 0, width: 9, height: 9 }),
    windowList() { return this.list.slice(); },
    get stackingOrder() { return this.list.slice(); },
    get activeWindow() { return this._active; },
    set activeWindow(w) { if (w !== this._active) { this._active = w; this.windowActivated.emit(w); } }
};
const card = (id) => new W(id, { caption: HUD_TITLE, pid: OWN_PID, resourceClass: HUD_APP });
// KWin's own idea: a new window gets the keyboard, after a close the topmost.
function add(w) { workspace.list.push(w); workspace.activeWindow = w; workspace.windowAdded.emit(w); return w; }
function top() { return workspace.list.filter((w) => !w.minimized).pop() || null; }
function close(w, removedFirst) {
    w.deleted = true;
    workspace.list = workspace.list.filter((x) => x !== w);
    if (removedFirst) { workspace.windowRemoved.emit(w); }
    if (workspace._active === w) { workspace.activeWindow = top(); }
    if (!removedFirst) { workspace.windowRemoved.emit(w); }
}
function give(w) { const TARGET = String(w.internalId); GIVE FOCUS }
"#;

    fn play(scenario: &str) -> Option<Vec<String>> {
        let hud = HudMatch {
            app_id: "a.b".into(),
            title: "card".into(),
        };
        let focus = "workspace.activeWindow = w;";
        let js = format!(
            "{}{}{}{JS_COMMON}\n{JS_HUD}\nconst a = add(new W(\"a\")), b = add(new W(\"b\"));\n\
             (() => {{ {JS_LOADED}\n }})();\n{scenario}\nconsole.log(JSON.stringify(log));",
            hud_consts(&hud, 7).unwrap(),
            orphan_consts("a.b").unwrap(),
            KWIN_JS.replace("GIVE", JS_GIVE).replace("FOCUS", focus),
        );
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(js)
            .output();
        let Ok(out) = out else {
            assert!(
                std::env::var("KPB_REQUIRE_DBUS_TESTS").as_deref() != Ok("1"),
                "node is required (KPB_REQUIRE_DBUS_TESTS=1)"
            );
            eprintln!("skipped: no node");
            return None;
        };
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        Some(serde_json::from_slice(&out.stdout).unwrap())
    }

    /// Each step's reports; the first is that of the start.
    fn plays(scenario: &str, want: &[&str]) {
        for removed_first in [true, false] {
            let s = scenario.replace("gone(", "((w) => close(w, FIRST))(");
            let s = s.replace("FIRST", &removed_first.to_string());
            if let Some(got) = play(&s) {
                assert_eq!(got, want, "{s}");
            }
        }
    }

    #[test]
    fn a_card_never_has_the_keyboard_it_was_not_given() {
        // Shown without focus; then the window under it closes, and the next.
        plays(
            "const c = add(card(\"c\")); gone(b); gone(a);",
            &["b", "b", "a", ""],
        );
        // Minimised instead.
        plays(
            "const c = add(card(\"c\")); b.minimized = true; workspace.activeWindow = c;",
            &["b", "b", "a"],
        );
        // A click on a card with buttons: the window keeps the keyboard.
        plays(
            "const c = add(card(\"c\")); workspace.activeWindow = c;",
            &["b", "b", "b"],
        );
        // A helper window that nobody sees is no choice.
        plays(
            "a.skipSwitcher = true; const c = add(card(\"c\")); gone(b);",
            &["b", "b", ""],
        );
        // Nobody else is there.
        plays(
            "gone(a); gone(b); const c = add(card(\"c\"));",
            &["b", "", ""],
        );
    }

    /// The desktop (a widget on it), a panel's popup and KRunner are no normal
    /// windows, and they have text fields.
    #[test]
    fn the_desktop_and_popups_keep_the_keyboard_under_a_card() {
        for kind in ["desktopWindow", "popupWindow", "dock"] {
            let plasma = format!(
                "const p = add(new W(\"p\", {{ normalWindow: false, {kind}: true, skipSwitcher: true }}));"
            );
            // Shown, clicked, given and clicked again.
            plays(
                &format!("{plasma} const c = add(card(\"c\")); workspace.activeWindow = c;"),
                &["b", "p", "p", "p"],
            );
            plays(
                &format!(
                    "{plasma} const c = add(card(\"c\")); give(c); workspace.activeWindow = p; workspace.activeWindow = c;"
                ),
                &["b", "p", "p", "c card", "p", "c card"],
            );
            // Gone: a panel or the desktop is not what comes next.
            plays(
                &format!(
                    "{plasma} workspace.activeWindow = b; const c = add(card(\"c\")); gone(b);"
                ),
                &["b", "p", "b", "b", "a"],
            );
        }
    }

    #[test]
    fn the_next_window_is_the_last_used_one_that_is_here() {
        // Not the topmost: d is above, a was used later.
        plays(
            "const d = add(new W(\"d\")); workspace.activeWindow = a; workspace.activeWindow = b; const c = add(card(\"c\")); gone(b);",
            &["b", "d", "a", "b", "b", "a"],
        );
        // A video in a corner, also when it had the keyboard for a moment.
        plays(
            "const v = add(new W(\"v\", { keepAbove: true })); workspace.activeWindow = b; const c = add(card(\"c\")); gone(b); gone(a);",
            &["b", "v", "b", "b", "a", "v"],
        );
        // Another activity or desktop: nobody, rather than a switch.
        for away in ["activities = [\"two\"]", "desktops = [{ id: 2 }]"] {
            plays(
                &format!("a.{away}; const c = add(card(\"c\")); gone(b);"),
                &["b", "b", ""],
            );
        }
        plays(
            "a.activities = [\"one\"]; const c = add(card(\"c\")); gone(b);",
            &["b", "b", "a"],
        );
    }

    #[test]
    fn a_card_keeps_the_keyboard_it_was_given() {
        // Given twice, left for a window, and clicked again.
        plays(
            "const c = add(card(\"c\")); give(c); give(c); workspace.activeWindow = a; workspace.activeWindow = c;",
            &["b", "b", "c card", "a", "c card"],
        );
        // Its window closes: it goes on. The next card starts without.
        plays(
            "const c = add(card(\"c\")); give(c); gone(b); gone(c); const d = add(card(\"d\")); gone(a);",
            &["b", "b", "c card", "a", "a", ""],
        );
        // Handed back, and then that window closes: not in its place.
        plays(
            "const c = add(card(\"c\")); give(c); workspace.activeWindow = b; gone(b);",
            &["b", "b", "c card", "b", "a"],
        );
        // Given while nobody has the keyboard.
        plays(
            "const c = add(card(\"c\")); gone(b); gone(a); give(c);",
            &["b", "b", "a", "", "c card"],
        );
    }
}
