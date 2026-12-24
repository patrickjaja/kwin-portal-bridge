//! `doctor`: the Computer Use bridge CLI contract v1 self-report
//! (claude-desktop-extra `docs/computer-use-bridge-contract.md`).
//!
//! Always exits 0 with one JSON object. Never opens a portal session, never
//! shows a dialog and never creates files: the backend check is a few cheap
//! session-bus name queries under a short timeout, the daemon check one ping
//! on its socket, the `atspi` key `cu_atspi::doctor` (read only, except that
//! it restores IsEnabled for a lease whose holders all died). `abortWatch`
//! (optional contract addition) only asks whether kglobalaccel owns its name: nothing is
//! registered. `capabilities` (additive) comes from one Wayland registry
//! round trip on its own thread, bounded like the bus probe.

use std::sync::mpsc;
use std::time::Duration;

use cu_abort_watch::{AbortWatchDoctor, Mechanism};
use dbus::blocking::Connection;
use serde_json::{Value, json};

use crate::daemon::{probe_daemon, socket_path};
use crate::token_store::TokenStore;

/// Budget for the whole session-bus probe (connect + name queries).
const BUS_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Per-call D-Bus timeout inside the probe.
const BUS_CALL_TIMEOUT: Duration = Duration::from_millis(1000);
/// Budget for the Wayland registry probe (connect + one round trip), counted
/// from the start of `doctor`: it runs beside the other probes.
const WAYLAND_PROBE_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long the session daemon gets to answer a ping.
const DAEMON_PING_TIMEOUT: Duration = Duration::from_secs(1);

const KWIN_NAME: &str = "org.kde.KWin";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_KDE_NAME: &str = "org.freedesktop.impl.portal.desktop.kde";
const KGLOBALACCEL_NAME: &str = crate::abort_watch::KGA_NAME;

pub async fn report() -> Value {
    let wayland_started = std::time::Instant::now();
    let wayland = spawn_wayland_probe();
    let bus = probe_bus_bounded();
    let (backend_reachable, backend_error) = match &bus {
        Ok(bus) => backend_verdict(bus),
        Err(error) => (false, Some(error.clone())),
    };
    let store = TokenStore::locate().ok();
    let restore_token_present = store
        .as_ref()
        .is_some_and(|store| matches!(store.load(), Ok(Some(_))));
    // The accessibility probe has its own 5 s deadline and never fails.
    let (daemon, atspi) =
        tokio::join!(probe_daemon(DAEMON_PING_TIMEOUT), crate::ax::doctor_atspi());
    let name_state = |pick: fn(&BusProbe) -> NameState| {
        bus.as_ref()
            .map_or(Value::Null, |bus| Value::from(pick(bus).as_str()))
    };

    let globals = wayland
        .recv_timeout(WAYLAND_PROBE_TIMEOUT.saturating_sub(wayland_started.elapsed()))
        .ok()
        .flatten();
    let quick_write = crate::quick_write::doctor(
        bus.as_ref().is_ok_and(|bus| bus.kwin == NameState::Running),
        bus.as_ref()
            .is_ok_and(|bus| bus.kglobalaccel == NameState::Running),
        globals.is_some_and(|g| g.data_control),
        atspi["bus"] == true,
    );

    json!({
        "contract": 1,
        "bridge": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
        "backend": "kwin-portal",
        "session_match": kde_wayland_session(),
        "backend_reachable": backend_reachable,
        "backend_error": backend_error,
        "session_supported": true,
        "restore_token_present": restore_token_present,
        "restore_token_path": store.as_ref().map(|store| store.path().display().to_string()),
        "daemon_running": daemon.answering,
        "session_socket": socket_path().ok().map(|path| path.display().to_string()),
        "stopped_by_user": crate::stop_marker::exists(),
        // Bridge-specific extras.
        "daemon_pid": daemon.pid,
        "current_desktop": env_or_null("XDG_CURRENT_DESKTOP"),
        "session_type": env_or_null("XDG_SESSION_TYPE"),
        "wayland_display": env_or_null("WAYLAND_DISPLAY"),
        "kwin": name_state(|bus| bus.kwin),
        "portal": name_state(|bus| bus.portal),
        "portal_kde_backend": name_state(|bus| bus.portal_kde),
        "kglobalaccel": name_state(|bus| bus.kglobalaccel),
        // Contract v2: can `abort-watch` arm here?
        "abortWatch": abort_watch_verdict(
            &bus,
            std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| std::path::Path::new(&dir).is_absolute()),
        ),
        // Optional (#306): AT-SPI state; absent = no accessibility support.
        "atspi": atspi,
        // Additive: what the `overlay` subcommand can do here, and that
        // KWIN_PORTAL_BRIDGE_SESSION_OVERLAY=0 is honored.
        "capabilities": capabilities(globals.as_ref()),
        // Additive: what the `quick-write` subcommand can do here.
        "quickWrite": quick_write,
    })
}

/// The overlay-relevant globals the compositor advertises.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OverlayGlobals {
    layer_shell: bool,
    alpha_modifier: bool,
    fractional_scale: bool,
    viewporter: bool,
    /// `ext_data_control_manager_v1` or `zwlr_data_control_manager_v1`.
    data_control: bool,
}

impl OverlayGlobals {
    fn from_interfaces<'a>(interfaces: impl IntoIterator<Item = &'a str>) -> Self {
        let mut globals = Self::default();
        for interface in interfaces {
            match interface {
                "zwlr_layer_shell_v1" => globals.layer_shell = true,
                "wp_alpha_modifier_v1" => globals.alpha_modifier = true,
                "wp_fractional_scale_manager_v1" => globals.fractional_scale = true,
                "wp_viewporter" => globals.viewporter = true,
                "ext_data_control_manager_v1" | "zwlr_data_control_manager_v1" => {
                    globals.data_control = true;
                }
                _ => {}
            }
        }
        globals
    }
}

/// `capabilities`, the same keys and meaning as wlroots-bridge's: `overlay`
/// = zwlr_layer_shell_v1 advertised; `overlay_alpha_modifier` = also
/// wp_alpha_modifier_v1 (fades, capture hide); `overlay_fractional_scale`
/// = also wp_fractional_scale_manager_v1 and wp_viewporter. All false when
/// the compositor did not answer. `session_overlay_opt_out`: this build
/// honors KWIN_PORTAL_BRIDGE_SESSION_OVERLAY=0.
fn capabilities(globals: Option<&OverlayGlobals>) -> Value {
    let g = globals.copied().unwrap_or_default();
    json!({
        "overlay": g.layer_shell,
        "overlay_alpha_modifier": g.layer_shell && g.alpha_modifier,
        "overlay_fractional_scale": g.layer_shell && g.fractional_scale && g.viewporter,
        "session_overlay_opt_out": true,
    })
}

/// Start the registry probe on its own thread (a stuck compositor must not
/// hold up `doctor`); the receiver gets `None` when there is no compositor.
fn spawn_wayland_probe() -> mpsc::Receiver<Option<OverlayGlobals>> {
    let (sender, receiver) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("doctor-wayland-probe".to_owned())
        .spawn(move || {
            let _ = sender.send(probe_wayland());
        });
    receiver
}

fn probe_wayland() -> Option<OverlayGlobals> {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_registry;
    use wayland_client::{Connection, Dispatch, QueueHandle};

    struct Probe;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    // Only a configured display: never guess `wayland-0`.
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|value| value.is_empty())
        && std::env::var_os("WAYLAND_SOCKET").is_none()
    {
        return None;
    }
    let conn = Connection::connect_to_env().ok()?;
    let (globals, _queue) = registry_queue_init::<Probe>(&conn).ok()?;
    Some(globals.contents().with_list(|list| {
        OverlayGlobals::from_interfaces(list.iter().map(|global| global.interface.as_str()))
    }))
}

/// The bridge serves this session when it is KDE Plasma on Wayland.
pub(crate) fn kde_wayland_session() -> bool {
    crate::desktop_apps::current_desktops().contains("kde") && wayland_session()
}

pub(crate) fn wayland_session() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland")
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

fn env_or_null(name: &str) -> Value {
    std::env::var(name).map_or(Value::Null, Value::String)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameState {
    /// Owned on the bus right now.
    Running,
    /// Not running, but the bus starts it on first use.
    Activatable,
    Absent,
}

impl NameState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Activatable => "activatable",
            Self::Absent => "absent",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BusProbe {
    kwin: NameState,
    portal: NameState,
    portal_kde: NameState,
    kglobalaccel: NameState,
}

/// `abort-watch` needs kglobalaccel running (it is never started for us)
/// and an absolute `$XDG_RUNTIME_DIR` for the cross-profile holder set.
///
/// Adds `consumes`: `true` when available (kglobalaccel takes the key from
/// applications while armed), `null` when unavailable.
fn abort_watch_verdict(bus: &Result<BusProbe, String>, runtime_dir: bool) -> Value {
    let base = abort_watch_base(bus, runtime_dir);
    let available = base.available;
    let mut value = base.to_value();
    value["consumes"] = available.then_some(true).into();
    value
}

fn abort_watch_base(bus: &Result<BusProbe, String>, runtime_dir: bool) -> AbortWatchDoctor {
    let mechanism = Some(Mechanism::Kglobalaccel);
    match bus {
        Err(error) => AbortWatchDoctor::unavailable(mechanism, error.clone()),
        Ok(bus) if bus.kglobalaccel != NameState::Running => AbortWatchDoctor::unavailable(
            mechanism,
            format!(
                "{KGLOBALACCEL_NAME} is not running on the session bus (no KDE global shortcuts)"
            ),
        ),
        Ok(_) if !runtime_dir => {
            AbortWatchDoctor::unavailable(mechanism, "XDG_RUNTIME_DIR is not set")
        }
        Ok(_) => AbortWatchDoctor::available(Mechanism::Kglobalaccel),
    }
}

/// Reachable when KWin is on the bus and the portal is running or can be
/// started; otherwise why not.
fn backend_verdict(bus: &BusProbe) -> (bool, Option<String>) {
    let mut missing = Vec::new();
    if bus.kwin != NameState::Running {
        missing.push(format!(
            "{KWIN_NAME} is not on the session bus (KWin not running?)"
        ));
    }
    if bus.portal == NameState::Absent {
        missing.push(format!(
            "{PORTAL_NAME} is neither running nor activatable (xdg-desktop-portal missing?)"
        ));
    }
    if missing.is_empty() {
        (true, None)
    } else {
        (false, Some(missing.join("; ")))
    }
}

/// The bus probe on its own thread: libdbus has no connect timeout, and an
/// unreachable bus must still leave `doctor` answering promptly.
fn probe_bus_bounded() -> Result<BusProbe, String> {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("doctor-bus-probe".to_owned())
        .spawn(move || {
            let _ = sender.send(probe_bus());
        });
    if let Err(error) = spawned {
        return Err(format!("failed to start the session bus probe: {error}"));
    }
    receiver
        .recv_timeout(BUS_PROBE_TIMEOUT)
        .unwrap_or_else(|_| {
            Err(format!(
                "the session bus did not answer within {}ms",
                BUS_PROBE_TIMEOUT.as_millis()
            ))
        })
}

fn probe_bus() -> Result<BusProbe, String> {
    let connection = Connection::new_session()
        .map_err(|error| format!("cannot connect to the session bus: {error}"))?;
    let bus = connection.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        BUS_CALL_TIMEOUT,
    );
    let (activatable,): (Vec<String>,) = bus
        .method_call("org.freedesktop.DBus", "ListActivatableNames", ())
        .map_err(|error| format!("session bus query failed: {error}"))?;
    let state = |name: &str| -> Result<NameState, String> {
        let (owned,): (bool,) = bus
            .method_call("org.freedesktop.DBus", "NameHasOwner", (name,))
            .map_err(|error| format!("session bus query failed: {error}"))?;
        Ok(if owned {
            NameState::Running
        } else if activatable.iter().any(|candidate| candidate == name) {
            NameState::Activatable
        } else {
            NameState::Absent
        })
    };
    Ok(BusProbe {
        kwin: state(KWIN_NAME)?,
        portal: state(PORTAL_NAME)?,
        portal_kde: state(PORTAL_KDE_NAME)?,
        kglobalaccel: state(KGLOBALACCEL_NAME)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(kwin: NameState, portal: NameState) -> BusProbe {
        BusProbe {
            kwin,
            portal,
            portal_kde: NameState::Absent,
            kglobalaccel: NameState::Absent,
        }
    }

    #[test]
    fn abort_watch_needs_a_running_kglobalaccel_and_a_runtime_dir() {
        let with = |kglobalaccel| {
            Ok(BusProbe {
                kglobalaccel,
                ..probe(NameState::Absent, NameState::Absent)
            })
        };
        // KWin and the portal do not matter (KDE < 6.6, X11).
        assert_eq!(
            abort_watch_verdict(&with(NameState::Running), true),
            json!({"available": true, "mechanism": "kglobalaccel", "reason": null, "consumes": true})
        );
        for (bus, runtime_dir, reason) in [
            (with(NameState::Activatable), true, KGLOBALACCEL_NAME),
            (with(NameState::Absent), true, KGLOBALACCEL_NAME),
            (with(NameState::Running), false, "XDG_RUNTIME_DIR"),
            (Err("no bus".to_owned()), true, "no bus"),
        ] {
            let value = abort_watch_verdict(&bus, runtime_dir);
            assert_eq!(value["available"], false, "{value}");
            assert_eq!(value["mechanism"], "kglobalaccel", "{value}");
            assert!(value["consumes"].is_null(), "{value}");
            assert!(
                value["reason"].as_str().unwrap().contains(reason),
                "{value}"
            );
        }
    }

    #[test]
    fn capabilities_json() {
        let all_false = json!({
            "overlay": false,
            "overlay_alpha_modifier": false,
            "overlay_fractional_scale": false,
            "session_overlay_opt_out": true,
        });
        // No compositor, or one without layer-shell.
        assert_eq!(capabilities(None), all_false);
        let no_layer_shell = OverlayGlobals::from_interfaces([
            "wl_compositor",
            "wp_alpha_modifier_v1",
            "wp_fractional_scale_manager_v1",
            "wp_viewporter",
        ]);
        assert_eq!(capabilities(Some(&no_layer_shell)), all_false);
        let full = OverlayGlobals {
            layer_shell: true,
            ..no_layer_shell
        };
        assert_eq!(
            capabilities(Some(&full)),
            json!({
                "overlay": true,
                "overlay_alpha_modifier": true,
                "overlay_fractional_scale": true,
                "session_overlay_opt_out": true,
            })
        );
        // Fractional scale needs the viewporter too.
        let bare = OverlayGlobals::from_interfaces([
            "zwlr_layer_shell_v1",
            "wp_fractional_scale_manager_v1",
        ]);
        assert_eq!(
            capabilities(Some(&bare)),
            json!({
                "overlay": true,
                "overlay_alpha_modifier": false,
                "overlay_fractional_scale": false,
                "session_overlay_opt_out": true,
            })
        );
    }

    #[test]
    fn reachable_needs_kwin_running_and_a_startable_portal() {
        assert_eq!(
            backend_verdict(&probe(NameState::Running, NameState::Running)),
            (true, None)
        );
        assert_eq!(
            backend_verdict(&probe(NameState::Running, NameState::Activatable)),
            (true, None)
        );
        let (reachable, error) = backend_verdict(&probe(NameState::Activatable, NameState::Absent));
        assert!(!reachable);
        let error = error.unwrap();
        assert!(
            error.contains(KWIN_NAME) && error.contains(PORTAL_NAME),
            "{error}"
        );
    }
}
