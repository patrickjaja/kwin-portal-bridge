use std::io::Write;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use dbus::blocking::{Connection, SyncConnection};
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::kwin_script::{self, Journal, Short};
use crate::model::{
    CursorPosition, ExcludeUpdate, Rect, ScreenInfo, WindowControlResult, WindowInfo,
};
use crate::util;

const DBUS_TIMEOUT: Duration = Duration::from_secs(5);
const SCRIPT_OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SCRIPT_OUTPUT_MAX_POLLS: usize = 20;
// KWin applies `workspace.activeWindow = target` asynchronously, so the very
// first verification read can still observe the previously-active window. Poll
// a few times with a short settle delay before giving up (the activation
// usually lands within one or two reads).
const ACTIVATION_POLL_INTERVAL: Duration = Duration::from_millis(60);
const ACTIVATION_MAX_POLLS: usize = 10;
const BRIDGE_PATH: &str = "/Bridge";
pub(crate) const BRIDGE_INTERFACE: &str = "org.kde.KWinPortalBridge";

pub struct KWinBackend;

impl KWinBackend {
    pub fn new() -> Self {
        Self
    }

    pub fn list_screens(&self) -> Result<Vec<ScreenInfo>> {
        let payload = run_json_script("kwin-portal-bridge-screens", SCRIPTS.screens)?;
        parse_payload(payload)
    }

    pub fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let payload = run_json_script("kwin-portal-bridge-windows", SCRIPTS.windows)?;
        parse_payload(payload)
    }

    pub fn cursor_position(&self) -> Result<CursorPosition> {
        let payload = run_json_script("kwin-portal-bridge-cursor", SCRIPTS.cursor)?;
        parse_payload(payload)
    }

    pub fn set_exclude_from_capture(
        &self,
        windows: &[String],
        value: bool,
    ) -> Result<ExcludeUpdate> {
        if windows.is_empty() {
            bail!("at least one --window must be provided");
        }

        // serde_json leaves U+2028/U+2029 unescaped, which are invalid inside
        // string literals for older JS engines — escape them so a hostile or
        // odd window id can't turn the generated script into a syntax error.
        let args_json = serde_json::to_string(windows)?
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        // SCRIPT_HEADER is prepended by render_script (along with the bridge
        // constants), so the body only carries its own inputs and logic.
        let script = format!(
            "const TARGET_WINDOWS = {args_json};\nconst TARGET_VALUE = {value};\n{SCRIPT_SET_EXCLUDE}"
        );

        let payload = run_json_script("kwin-portal-bridge-exclude", &script)?;
        let updated: ExcludeUpdate = parse_payload(payload)?;

        // Compare id sets, not counts: duplicate --window arguments and the
        // per-window result list would otherwise report failure after the
        // mutation already succeeded.
        let updated_ids: std::collections::HashSet<&str> =
            updated.windows.iter().map(String::as_str).collect();
        let missing: Vec<&str> = windows
            .iter()
            .map(String::as_str)
            .filter(|id| !updated_ids.contains(id))
            .collect();
        if !missing.is_empty() {
            bail!(
                "KWin did not match requested window(s): {}",
                missing.join(", ")
            );
        }

        Ok(updated)
    }

    pub fn activate_window(&self, window_id: &str) -> Result<()> {
        let script = format!("const TARGET_WINDOW = {window_id:?};\n{SCRIPT_ACTIVATE_WINDOW}");

        run_script("kwin-portal-bridge-activate", &script, false, None, None)?;

        // The activation above is asynchronous: KWin may not have switched the
        // active window by the time the next read returns. Poll until the
        // requested window (or one of its transient children) becomes active,
        // rather than bailing on the first mismatch.
        let mut last_active: Option<String> = None;
        for attempt in 0..ACTIVATION_MAX_POLLS {
            if attempt > 0 {
                thread::sleep(ACTIVATION_POLL_INTERVAL);
            }

            if let Some(active) = self
                .list_windows()?
                .into_iter()
                .find(|window| window.is_active)
            {
                if active.id == window_id || active.is_transient_for_window(window_id) {
                    return Ok(());
                }
                last_active = Some(active.id);
            }
        }

        match last_active {
            Some(active_id) => bail!(
                "KWin activated `{active_id}`, but `{window_id}` was requested \
                 (after {ACTIVATION_MAX_POLLS} attempts)"
            ),
            None => bail!("KWin did not report an active window after activation"),
        }
    }

    pub fn set_window_geometry(
        &self,
        window_id: &str,
        geometry: &Rect,
    ) -> Result<WindowControlResult> {
        let geometry_json = serde_json::to_string(geometry)?;
        let script = format!(
            "const TARGET_WINDOW = {window_id:?};\nconst TARGET_GEOMETRY = {geometry_json};\n{}",
            SCRIPTS.set_window_geometry
        );

        let payload = run_json_script("kwin-portal-bridge-set-window-geometry", &script)?;
        parse_payload(payload)
    }

    /// One window by id for `ax-find`: identity plus frame and client
    /// geometry (KWin logical px) and whether it is an XWayland client.
    /// `None` when KWin has no window with that id. Kept apart from `windows`,
    /// whose output shape is frozen by the bridge contract.
    pub fn ax_window(&self, window_id: &str) -> Result<Option<AxWindow>> {
        let script = format!(
            "const TARGET_WINDOW = {};\n{SCRIPT_AX_WINDOW}",
            js_string(window_id)?
        );
        let payload = run_json_script("kwin-portal-bridge-ax-window", &script)?;
        let lookup: AxWindowLookup = parse_payload(payload)?;
        Ok(if lookup.found { lookup.window } else { None })
    }

    pub fn set_window_keep_above(
        &self,
        window_id: &str,
        value: bool,
    ) -> Result<WindowControlResult> {
        let script = format!(
            "const TARGET_WINDOW = {window_id:?};\nconst TARGET_VALUE = {value};\n{}",
            SCRIPTS.set_window_keep_above
        );

        let payload = run_json_script("kwin-portal-bridge-set-window-keep-above", &script)?;
        parse_payload(payload)
    }
}

/// What `SCRIPT_AX_WINDOW` reports for one window.
#[derive(Debug, Clone, Deserialize)]
pub struct AxWindow {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, deserialize_with = "crate::model::lenient_pid")]
    pub pid: Option<u32>,
    #[serde(default)]
    pub desktop_file_name: Option<String>,
    #[serde(default)]
    pub resource_class: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    /// `frameGeometry`: decorated window rect, global logical px.
    pub frame_geometry: Rect,
    /// `clientGeometry`: the rect without server-side decorations.
    #[serde(default)]
    pub client_geometry: Option<Rect>,
    /// `x11Client` (XWayland); null when KWin exposes neither it nor
    /// `waylandClient` nor a recognisable class name.
    #[serde(default)]
    pub x11: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct AxWindowLookup {
    found: bool,
    #[serde(default)]
    window: Option<AxWindow>,
}

/// A JS string literal for a generated KWin script. serde_json leaves
/// U+2028/U+2029 unescaped, which older JS engines reject inside literals.
pub(crate) fn js_string(value: &str) -> Result<String> {
    Ok(serde_json::to_string(value)?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

fn parse_payload<T: DeserializeOwned>(payload: String) -> Result<T> {
    serde_json::from_str(&payload).context("failed to decode KWin JSON payload")
}

pub(crate) fn run_json_script(script_name: &str, script_body: &str) -> Result<String> {
    let payload = run_script(script_name, script_body, true, None, None)?;
    payload.ok_or_else(|| anyhow!("KWin script finished without a result payload"))
}

/// [`run_json_script`] for callers that must answer in time: gives up after
/// `limit`, whatever KWin does. `journal`: see [`Journal`].
pub(crate) fn run_json_script_within(
    script_name: &str,
    script_body: &str,
    limit: Duration,
    journal: &Journal,
) -> Result<String> {
    let until = Instant::now() + limit;
    run_script(script_name, script_body, true, Some(until), Some(journal))?
        .ok_or_else(|| anyhow!("KWin script finished without a result payload"))
}

/// Per D-Bus call: the usual limit, or what is left until `until`.
fn call_timeout(until: Option<Instant>) -> Duration {
    until.map_or(DBUS_TIMEOUT, |t| {
        t.saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(50), DBUS_TIMEOUT)
    })
}

fn run_script(
    script_name: &str,
    script_body: &str,
    require_result: bool,
    until: Option<Instant>,
    journal: Option<&Journal>,
) -> Result<Option<String>> {
    let kwin_conn =
        Connection::new_session().context("failed to connect to the session bus for KWin")?;

    let receiver_conn =
        SyncConnection::new_session().context("failed to create a session bus receiver")?;
    let dbus_addr = receiver_conn.unique_name().to_string();
    let messages = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let message_sink = Arc::clone(&messages);

    let _receiver = receiver_conn.start_receive(
        MatchRule::new_method_call(),
        Box::new(move |message, _connection| {
            if let Some(member) = message.member()
                && let Some(arg) = message.get1::<String>()
                && let Ok(mut guard) = message_sink.lock()
            {
                guard.push((member.to_string(), arg));
            }
            true
        }),
    );

    let mut script_file = tempfile::NamedTempFile::with_prefix("kwin-portal-bridge-")?;
    let unique_name = format!("{script_name}-{}", unique_suffix());
    let script = render_script(&dbus_addr, script_body);
    script_file.write_all(script.as_bytes())?;
    script_file.write_all(kwin_script::unload_itself(&unique_name).as_bytes())?;
    let script_path = script_file.into_temp_path();

    let file = script_path
        .to_str()
        .context("temporary KWin script path is not valid UTF-8")?
        .to_owned();
    let kwin = kwin_script::KWin {
        conn: &kwin_conn,
        file: &file,
        timeout: || call_timeout(until),
    };
    let loaded = Short::start(&kwin, &unique_name, journal)
        .with_context(|| format!("failed to run the KWin script `{script_name}`"))?;
    // KWin has read it: a process that is killed from here on leaves no file.
    drop(script_path);

    for _ in 0..SCRIPT_OUTPUT_MAX_POLLS {
        receiver_conn
            .process(SCRIPT_OUTPUT_POLL_INTERVAL.min(call_timeout(until)))
            .context("failed while waiting for KWin script output")?;

        if messages_include_terminal_event(&messages)? || until.is_some_and(|t| Instant::now() >= t)
        {
            break;
        }
    }

    drop(loaded);

    let received = messages
        .lock()
        .map_err(|_| anyhow!("message receiver lock poisoned"))?;

    if let Some((_, error)) = received.iter().find(|(kind, _)| kind == "error") {
        bail!("KWin script error: {error}");
    }

    let payload = received
        .iter()
        .find(|(kind, _)| kind == "result")
        .map(|(_, payload)| payload.clone());

    if require_result && payload.is_none() {
        bail!("KWin script finished without a result payload");
    }

    Ok(payload)
}

fn messages_include_terminal_event(messages: &Arc<Mutex<Vec<(String, String)>>>) -> Result<bool> {
    let received = messages
        .lock()
        .map_err(|_| anyhow!("message receiver lock poisoned"))?;

    Ok(received
        .iter()
        .any(|(kind, _)| matches!(kind.as_str(), "result" | "error")))
}

fn unique_suffix() -> String {
    // Include the PID: concurrent invocations (e.g. parallel MCP tool calls)
    // can land in the same microsecond, and KWin rejects duplicate plugin
    // names with an opaque "refused to load script" error.
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros())
        .unwrap_or_default();
    format!("{}-{micros}", std::process::id())
}

pub(crate) fn render_script(dbus_addr: &str, script_body: &str) -> String {
    let overlay_names_json =
        serde_json::to_string(util::bridge_overlay_names()).unwrap_or_else(|_| "[]".to_owned());
    // The `const` declarations must precede SCRIPT_HEADER: KWin's QJSEngine
    // treats these bindings as living in the Temporal Dead Zone until their
    // declaration line, and it rejects the header functions (e.g. bridgeEmit)
    // that close over DBUS_DESTINATION with "Variable 'DBUS_DESTINATION' is
    // used before its declaration" if the functions are parsed first. Emitting
    // the constants up front is safe because SCRIPT_HEADER contains only
    // function declarations, so none of them execute before the consts exist.
    format!(
        "const DBUS_DESTINATION = {dbus_addr:?};\nconst BRIDGE_PATH = {BRIDGE_PATH:?};\nconst BRIDGE_INTERFACE = {BRIDGE_INTERFACE:?};\nconst BRIDGE_OVERLAY_NAMES = {overlay_names_json};\n{SCRIPT_HEADER}\n{script_body}\n"
    )
}

const SCRIPT_HEADER: &str = r#"
function bridgeRect(geometry) {
    return {
        x: Math.round(geometry.x),
        y: Math.round(geometry.y),
        width: Math.round(geometry.width),
        height: Math.round(geometry.height)
    };
}

function bridgeEmit(kind, payload) {
    callDBus(
        DBUS_DESTINATION,
        BRIDGE_PATH,
        BRIDGE_INTERFACE,
        kind,
        JSON.stringify(payload)
    );
}

function bridgeResult(payload) {
    bridgeEmit("result", payload);
}

function bridgeError(message) {
    bridgeEmit("error", { message: message });
}

function bridgeIsOverlayWindow(window) {
    if (!window) {
        return false;
    }
    const candidates = [window.resourceClass, window.resourceName, window.desktopFileName];
    for (let i = 0; i < candidates.length; i++) {
        const raw = candidates[i];
        if (!raw) {
            continue;
        }
        let normalized = String(raw).trim().toLowerCase();
        if (normalized.endsWith(".desktop")) {
            normalized = normalized.slice(0, -8);
        }
        if (BRIDGE_OVERLAY_NAMES.indexOf(normalized) !== -1) {
            return true;
        }
    }
    return false;
}

function bridgeWindowAppRef(window, seenIds, depth) {
    if (!window || depth <= 0) {
        return null;
    }

    const id = String(window.internalId || "");
    if (id && seenIds.includes(id)) {
        return null;
    }

    const nextSeenIds = id ? [...seenIds, id] : seenIds;
    return {
        id,
        desktop_file_name: window.desktopFileName || null,
        resource_class: window.resourceClass || null,
        resource_name: window.resourceName || null,
        transient: typeof window.transient === "boolean" ? window.transient : null,
        transient_for: bridgeWindowAppRef(window.transientFor, nextSeenIds, depth - 1)
    };
}
"#;

struct Scripts<'a> {
    screens: &'a str,
    windows: &'a str,
    cursor: &'a str,
    set_window_geometry: &'a str,
    set_window_keep_above: &'a str,
}

const SCRIPTS: Scripts<'static> = Scripts {
    screens: SCRIPT_SCREENS,
    windows: SCRIPT_WINDOWS,
    cursor: SCRIPT_CURSOR,
    set_window_geometry: SCRIPT_SET_WINDOW_GEOMETRY,
    set_window_keep_above: SCRIPT_SET_WINDOW_KEEP_ABOVE,
};

const SCRIPT_SCREENS: &str = r#"
try {
    function toArray(value) {
        if (!value) {
            return [];
        }

        if (Array.isArray(value)) {
            return value;
        }

        if (typeof value.length === "number") {
            try {
                return Array.from(value);
            } catch (_error) {
                const items = [];
                for (let i = 0; i < value.length; i++) {
                    items.push(value[i]);
                }
                return items;
            }
        }

        return [];
    }

    function sameScreen(a, b) {
        if (!a || !b) {
            return false;
        }

        if (a === b) {
            return true;
        }

        if (a.name && b.name && a.name === b.name) {
            return true;
        }

        const ag = a.geometry;
        const bg = b.geometry;
        return !!ag && !!bg &&
            ag.x === bg.x &&
            ag.y === bg.y &&
            ag.width === bg.width &&
            ag.height === bg.height;
    }

    const orderedScreens = toArray(workspace.screenOrder);
    const primaryScreen = orderedScreens.length > 0 ? orderedScreens[0] : null;
    const screens = workspace.screens.map((screen, index) => ({
        id: screen.name || `screen-${index}`,
        name: screen.name || `Screen ${index + 1}`,
        geometry: bridgeRect(screen.geometry),
        scale: typeof screen.devicePixelRatio === "number" ? screen.devicePixelRatio : screen.scale,
        refresh_millihz: screen.refreshRate,
        is_active: workspace.activeScreen === screen,
        is_primary: primaryScreen ? sameScreen(primaryScreen, screen) : index === 0
    }));
    bridgeResult(screens);
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_WINDOWS: &str = r#"
try {
    const windows = workspace.windowList().map((window, index) => {
        if (bridgeIsOverlayWindow(window) && !window.excludeFromCapture) {
            window.excludeFromCapture = true;
        }
        return {
        id: String(window.internalId),
        title: window.caption || "",
        geometry: bridgeRect(window.frameGeometry),
        pid: window.pid > 0 ? window.pid : null,
        desktop_file_name: window.desktopFileName || null,
        resource_class: window.resourceClass || null,
        resource_name: window.resourceName || null,
        window_role: window.windowRole || null,
        window_type: window.windowType ? String(window.windowType) : null,
        is_dock: typeof window.dock === "boolean" ? window.dock : null,
        is_desktop: typeof window.desktopWindow === "boolean" ? window.desktopWindow : null,
        is_visible: typeof window.visible === "boolean" ? window.visible : null,
        is_minimized: typeof window.minimized === "boolean" ? window.minimized : null,
        is_normal_window: typeof window.normalWindow === "boolean" ? window.normalWindow : null,
        is_dialog: typeof window.dialog === "boolean" ? window.dialog : null,
        transient: typeof window.transient === "boolean" ? window.transient : null,
        transient_for: bridgeWindowAppRef(window.transientFor, [String(window.internalId)], 8),
        output: window.output ? window.output.name : null,
        stacking_order: typeof window.stackingOrder === "number" ? window.stackingOrder : index,
        is_active: workspace.activeWindow === window,
        exclude_from_capture: !!window.excludeFromCapture,
        keep_above: typeof window.keepAbove === "boolean" ? window.keepAbove : null
        };
    });
    bridgeResult(windows);
} catch (error) {
    bridgeError(String(error));
}
"#;

// The class name (`KWin::X11Window(0x...)` / `KWin::XdgToplevelWindow(0x...)`
// from QJSEngine's QObject toString) is the working path on Plasma 6: the
// x11Client/waylandClient properties are absent there (KWin 6.7.2). They are
// still read first for older KWin builds that expose them.
const SCRIPT_AX_WINDOW: &str = r#"
try {
    let target = null;
    workspace.windowList().forEach((window) => {
        if (String(window.internalId) === TARGET_WINDOW) {
            target = window;
        }
    });

    if (!target) {
        bridgeResult({ found: false });
    } else {
        let x11 = null;
        if (typeof target.x11Client === "boolean") {
            x11 = target.x11Client;
        } else if (typeof target.waylandClient === "boolean") {
            x11 = !target.waylandClient;
        } else {
            const className = String(target);
            if (/X11Window|X11Client/.test(className)) {
                x11 = true;
            } else if (/XdgToplevelWindow|WaylandWindow/.test(className)) {
                x11 = false;
            }
        }
        bridgeResult({
            found: true,
            window: {
                id: String(target.internalId),
                title: target.caption || "",
                pid: target.pid > 0 ? target.pid : null,
                desktop_file_name: target.desktopFileName || null,
                resource_class: target.resourceClass || null,
                output: target.output ? target.output.name : null,
                frame_geometry: bridgeRect(target.frameGeometry),
                client_geometry: target.clientGeometry ? bridgeRect(target.clientGeometry) : null,
                x11: x11
            }
        });
    }
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_CURSOR: &str = r#"
try {
    const pos =
        (typeof workspace.cursorPos === "object" && workspace.cursorPos) ||
        (typeof workspace.cursorPosition === "object" && workspace.cursorPosition);
    if (!pos) {
        throw new Error("KWin did not expose workspace.cursorPos");
    }
    bridgeResult({
        x: Math.round(pos.x),
        y: Math.round(pos.y)
    });
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_SET_EXCLUDE: &str = r#"
try {
    const changed = [];
    workspace.windowList().forEach((window) => {
        const id = String(window.internalId);
        if (TARGET_WINDOWS.indexOf(id) !== -1) {
            window.excludeFromCapture = TARGET_VALUE;
            changed.push(id);
        }
    });
    bridgeResult({
        windows: changed,
        value: TARGET_VALUE
    });
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_ACTIVATE_WINDOW: &str = r#"
try {
    let target = null;
    workspace.windowList().forEach((window) => {
        if (String(window.internalId) === TARGET_WINDOW) {
            target = window;
        }
    });

    if (!target) {
        throw new Error(`No window found for id ${TARGET_WINDOW}`);
    }

    workspace.activeWindow = target;
    bridgeResult({ activated: TARGET_WINDOW });
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_SET_WINDOW_GEOMETRY: &str = r#"
try {
    let target = null;
    workspace.windowList().forEach((window) => {
        if (String(window.internalId) === TARGET_WINDOW) {
            target = window;
        }
    });

    if (!target) {
        throw new Error(`No window found for id ${TARGET_WINDOW}`);
    }

    const nextGeometry = Object.assign({}, target.frameGeometry);
    nextGeometry.x = TARGET_GEOMETRY.x;
    nextGeometry.y = TARGET_GEOMETRY.y;
    nextGeometry.width = TARGET_GEOMETRY.width;
    nextGeometry.height = TARGET_GEOMETRY.height;
    target.frameGeometry = nextGeometry;

    bridgeResult({
        windowId: TARGET_WINDOW,
        geometry: bridgeRect(target.frameGeometry),
        keepAbove: !!target.keepAbove
    });
} catch (error) {
    bridgeError(String(error));
}
"#;

const SCRIPT_SET_WINDOW_KEEP_ABOVE: &str = r#"
try {
    let target = null;
    workspace.windowList().forEach((window) => {
        if (String(window.internalId) === TARGET_WINDOW) {
            target = window;
        }
    });

    if (!target) {
        throw new Error(`No window found for id ${TARGET_WINDOW}`);
    }

    target.keepAbove = TARGET_VALUE;

    bridgeResult({
        windowId: TARGET_WINDOW,
        geometry: bridgeRect(target.frameGeometry),
        keepAbove: !!target.keepAbove
    });
} catch (error) {
    bridgeError(String(error));
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_window_lookup_decodes_the_script_payload() {
        let lookup: AxWindowLookup = serde_json::from_str(
            r#"{"found":true,"window":{"id":"{a1}","title":"Kate","pid":4242,
                "desktop_file_name":"org.kde.kate","resource_class":"kate","output":"DP-1",
                "frame_geometry":{"x":100,"y":50,"width":800,"height":630},
                "client_geometry":{"x":100,"y":80,"width":800,"height":600},"x11":false}}"#,
        )
        .unwrap();
        assert!(lookup.found);
        let window = lookup.window.unwrap();
        assert_eq!(window.client_geometry.unwrap().y, 80);
        assert_eq!(window.x11, Some(false));

        // KWin's own windows (decoration tooltips) report pid -1.
        let internal: AxWindowLookup = serde_json::from_str(
            r#"{"found":true,"window":{"id":"t","pid":-1,
                "frame_geometry":{"x":0,"y":0,"width":10,"height":10}}}"#,
        )
        .unwrap();
        assert_eq!(internal.window.unwrap().pid, None);

        let missing: AxWindowLookup = serde_json::from_str(r#"{"found":false}"#).unwrap();
        assert!(!missing.found && missing.window.is_none());

        // Older KWin: no client geometry, no client-type property.
        let sparse: AxWindowLookup = serde_json::from_str(
            r#"{"found":true,"window":{"id":"w","pid":null,
                "frame_geometry":{"x":0,"y":0,"width":10,"height":10},
                "client_geometry":null,"x11":null}}"#,
        )
        .unwrap();
        let window = sparse.window.unwrap();
        assert!(window.client_geometry.is_none() && window.x11.is_none());
        assert_eq!(window.title, "");
    }

    #[test]
    fn js_string_escapes_hostile_ids() {
        assert_eq!(js_string("a\"b").unwrap(), r#""a\"b""#);
        assert_eq!(js_string("x\u{2028}y").unwrap(), r#""x\u2028y""#);
        let script = render_script(
            ":1.1",
            &format!("const TARGET_WINDOW = {};", js_string("}\n").unwrap()),
        );
        assert!(script.contains(r#"const TARGET_WINDOW = "}\n";"#));
    }

    // Regression guard for https://github.com/mosi0815/kwin-portal-bridge/issues/1:
    // KWin's QJSEngine rejects the header with "Variable 'DBUS_DESTINATION' is
    // used before its declaration" unless the bridge constants are declared
    // ahead of the header functions that close over them.
    #[test]
    fn const_declarations_precede_header_usage() {
        let script = render_script(":1.42", "bridgeResult({ ok: true });");

        let decl = script
            .find("const DBUS_DESTINATION")
            .expect("DBUS_DESTINATION must be declared");
        let first_use = script
            .find("bridgeEmit")
            .expect("header must reference DBUS_DESTINATION via bridgeEmit");

        assert!(
            decl < first_use,
            "const DBUS_DESTINATION (at {decl}) must be declared before the header \
             functions that use it (first bridgeEmit at {first_use})"
        );
    }
}
