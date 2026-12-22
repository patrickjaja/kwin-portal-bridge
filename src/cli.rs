use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "kwin-portal-bridge",
    version,
    about = "KWin + portal support bridge for Linux computer-use tooling."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the standalone MCP server on stdio.
    #[cfg(feature = "mcp")]
    Mcp,
    /// Start a long-lived portal session daemon for this tool-use lock.
    SessionStart {
        #[arg(long, default_value_t = false)]
        foreground: bool,
    },
    /// Report the bridge, backend, session and grant state as JSON (CLI contract v1).
    Doctor,
    /// Watch for the user's Escape (kglobalaccel global shortcut) while Computer Use runs;
    /// JSON lines on stdout, `suspend` / `resume` on stdin (optional part of the CLI contract).
    AbortWatch,
    /// Long-running desktop side of Quick write (optional contract addition):
    /// JSON lines, requests on stdin, events and responses on stdout.
    ///
    /// Hold keys, focused-field probe, clipboard, paste and the placement of
    /// the Quick write card, protocol 1. A desktop that cannot be served
    /// answers one `unavailable` line and exits 0. Ends on stdin EOF, `quit`,
    /// SIGTERM or the end of `--own-pid`, and removes everything it added.
    QuickWrite(crate::quick_write::QuickWriteArgs),
    /// Cleans up after a killed `quick-write`, which starts it.
    #[command(hide = true)]
    QuickWriteGuard(crate::quick_write::guard::GuardArgs),
    /// Draw Claude's Computer Use edge indicator and drawn cursor (cu-overlay protocol
    /// 1): commands as JSON lines on stdin, events on stdout (optional part of the CLI contract).
    ///
    /// A click-through wlr-layer-shell surface (namespace `claude-cu-overlay`) kept out of
    /// screen captures through KWin's excludeFromCapture. stdout carries protocol lines
    /// only; diagnostics go to stderr. No session or daemon needed. Exit 0 on stdin EOF or
    /// the parent's death (CLAUDE_CU_PARENT_PID, else the direct parent), 1 when the display
    /// or stdout is lost, 2 without layer-shell or when `show` names an unknown output.
    Overlay,
    /// End the long-lived portal session daemon for this tool-use lock.
    SessionEnd,
    /// Forget the remembered screen-sharing choice so the next session shows the consent dialog again.
    ForgetSession,
    /// Enumerate screens through a KWin script.
    Screens,
    /// Enumerate windows through a KWin script.
    Windows,
    /// Report the current global cursor position in logical coordinates.
    CursorPosition,
    /// Move and resize a window through a KWin script.
    SetWindowGeometry {
        #[arg(long)]
        window: String,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long)]
        width: i32,
        #[arg(long)]
        height: i32,
    },
    /// Set or clear a window's keep-above flag through a KWin script.
    SetWindowKeepAbove {
        #[arg(long)]
        window: String,
        #[arg(long, action = clap::ArgAction::Set)]
        value: bool,
    },
    /// Focus and raise a window through a KWin script.
    ActivateWindow {
        #[arg(long)]
        window: String,
    },
    /// Preview the set of apps that would be hidden from capture for an action.
    PreviewHideSet {
        #[arg(long = "allowed-bundle-id")]
        allowed_bundle_ids: Vec<String>,
        #[arg(long, default_value = "com.anthropic.claude-code.cli-no-window")]
        host_bundle_id: String,
        #[arg(long)]
        display: Option<String>,
    },
    /// Enumerate launchable desktop applications from installed desktop entries.
    ListInstalledApps,
    /// Resolve a desktop-entry icon and return it as a data URL.
    GetAppIcon {
        #[arg(long)]
        target: String,
    },
    /// Launch an installed desktop application by bundle id, desktop id, name, or path.
    OpenApp {
        #[arg(long)]
        app: String,
    },
    /// Report the currently active app.
    FrontmostApp,
    /// Report the topmost app at a global logical point.
    AppUnderPoint {
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
    },
    /// Move the pointer to a global logical point.
    PointerMove {
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
    },
    /// Click at a global logical point without executor-side allowlist checks.
    PointerClick {
        #[arg(long = "modifier")]
        modifiers: Vec<String>,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long, default_value = "left")]
        button: String,
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    /// Scroll at a global logical point without executor-side allowlist checks.
    PointerScroll {
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long, allow_hyphen_values = true, default_value_t = 0.0)]
        dx: f64,
        #[arg(long, allow_hyphen_values = true, default_value_t = 0.0)]
        dy: f64,
    },
    /// Drag between global logical points without executor-side allowlist checks.
    PointerDrag {
        #[arg(long, allow_hyphen_values = true)]
        from_x: i32,
        #[arg(long, allow_hyphen_values = true)]
        from_y: i32,
        #[arg(long, allow_hyphen_values = true)]
        to_x: i32,
        #[arg(long, allow_hyphen_values = true)]
        to_y: i32,
    },
    /// Send an executor-style key sequence such as `ctrl+c`.
    KeySequence {
        #[arg(long)]
        keys: String,
        #[arg(long)]
        repeat: Option<u32>,
    },
    /// Type text through the portal using keysyms instead of keycode chords.
    Type {
        #[arg(long)]
        text: String,
        #[arg(long, default_value_t = 12)]
        delay_ms: u64,
    },
    /// Hold one or more keys for a fixed duration in milliseconds.
    HoldKey {
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        #[arg(long)]
        duration_ms: u64,
    },
    /// Read text from the local clipboard while the session lock is active.
    ReadClipboard,
    /// Write text to the local clipboard while the session lock is active.
    WriteClipboard {
        #[arg(long)]
        text: String,
    },
    /// Press and hold the left mouse button until explicitly released.
    LeftMouseDown,
    /// Release the left mouse button if it is currently held.
    LeftMouseUp,
    /// Persistently mark disallowed windows as excludeFromCapture until restored.
    PrepareForAction {
        #[arg(long = "allowed-bundle-id")]
        allowed_bundle_ids: Vec<String>,
        #[arg(long, default_value = "com.anthropic.claude-code.cli-no-window")]
        host_bundle_id: String,
        #[arg(long)]
        display: Option<String>,
    },
    /// Restore windows previously hidden by `prepare-for-action`.
    RestorePrepareState,
    /// Capture a still frame through the portal/PipeWire path.
    Screenshot {
        #[arg(long)]
        display: Option<String>,
    },
    /// Capture a logical region within a display and return an executor-style zoom image.
    Zoom {
        #[arg(long)]
        display: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        x: i32,
        #[arg(long, allow_hyphen_values = true)]
        y: i32,
        #[arg(long)]
        w: i32,
        #[arg(long)]
        h: i32,
    },
    /// Serve the session daemon on a Unix socket (internal; spawned by `session-start`).
    #[command(hide = true)]
    ServeSession {
        #[arg(long)]
        socket: String,
    },
    /// Run the layer-shell session indicator overlay (internal; spawned by the session daemon).
    #[command(hide = true)]
    SessionOverlay {
        #[arg(long)]
        output: Option<String>,
    },
    /// Move the session indicator overlay to a specific display.
    SetOverlayDisplay {
        #[arg(long)]
        display: Option<String>,
    },
    /// Serve the teach overlay controller on a Unix socket (internal; spawned on demand).
    #[command(hide = true)]
    ServeTeachOverlay {
        #[arg(long)]
        socket: String,
    },
    /// Show a teach step from a JSON payload and wait for the user's response.
    TeachStep {
        #[arg(long)]
        payload: String,
        #[arg(long)]
        display: Option<String>,
    },
    /// Switch the teach overlay to its working indicator.
    TeachWorking,
    /// Hide the teach overlay.
    TeachHide,
    /// Move the teach overlay to a specific display.
    TeachDisplay {
        #[arg(long)]
        display: String,
    },
    /// Block until the teach overlay reports the next user event.
    TeachWaitEvent,
    /// Render a teach overlay preview from a JSON payload without a running session.
    TeachOverlayPreview {
        #[arg(long)]
        payload: String,
        #[arg(long)]
        display: Option<String>,
        #[arg(long, default_value_t = false)]
        working: bool,
        #[arg(long)]
        auto_exit_ms: Option<u64>,
    },
    /// Turn accessibility on for the Claude process (leased; screen readers untouched).
    AxEnable {
        #[arg(long)]
        holder_pid: u32,
    },
    /// Release the accessibility lease of a holder.
    AxRestore {
        #[arg(long)]
        holder_pid: u32,
    },
    /// List a window's accessible elements (AT-SPI).
    AxFind {
        #[arg(long)]
        window: String,
        #[command(flatten)]
        ax: cu_atspi::cli::AxFindFlags,
    },
    /// Act on an element returned by `ax-find` (click, focus, set-text via stdin, ensure-*, scroll-to, set-value).
    AxAction {
        #[command(flatten)]
        ax: cu_atspi::cli::AxActionFlags,
    },
    /// Print the accessibility features of this build as JSON (opens no bus).
    AxFeatures,
    /// The element with keyboard focus (role, selection, caret, takes text).
    AxFocused {
        #[command(flatten)]
        ax: cu_atspi::cli::AxFocusedFlags,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Command {
        let mut argv = vec!["kwin-portal-bridge"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .unwrap_or_else(|error| panic!("{args:?} did not parse: {error}"))
            .command
    }

    #[test]
    fn pointer_flags_accept_negative_coordinates() {
        assert!(matches!(
            parse(&["pointer-move", "--x", "-5", "--y", "-1080"]),
            Command::PointerMove { x: -5, y: -1080 }
        ));
        assert!(matches!(
            parse(&["pointer-click", "--x", "-1", "--y", "-2"]),
            Command::PointerClick { x: -1, y: -2, .. }
        ));
        assert!(matches!(
            parse(&["app-under-point", "--x", "-3", "--y", "-4"]),
            Command::AppUnderPoint { x: -3, y: -4 }
        ));
    }

    #[test]
    fn drag_endpoints_accept_negative_coordinates() {
        assert!(matches!(
            parse(&[
                "pointer-drag",
                "--from-x",
                "-10",
                "--from-y",
                "-20",
                "--to-x",
                "-30",
                "--to-y",
                "-40",
            ]),
            Command::PointerDrag {
                from_x: -10,
                from_y: -20,
                to_x: -30,
                to_y: -40,
            }
        ));
    }

    #[test]
    fn scroll_position_and_deltas_accept_negative_values() {
        let Command::PointerScroll { x, y, dx, dy } = parse(&[
            "pointer-scroll",
            "--x",
            "-5",
            "--y",
            "-6",
            "--dx",
            "-1.5",
            "--dy",
            "-3",
        ]) else {
            panic!("expected pointer-scroll");
        };
        assert_eq!((x, y), (-5, -6));
        assert_eq!((dx, dy), (-1.5, -3.0));
    }

    #[test]
    fn region_and_window_origins_accept_negative_values() {
        assert!(matches!(
            parse(&["zoom", "--x", "-7", "--y", "-8", "--w", "10", "--h", "10"]),
            Command::Zoom { x: -7, y: -8, .. }
        ));
        assert!(matches!(
            parse(&[
                "set-window-geometry",
                "--window",
                "w",
                "--x",
                "-1920",
                "--y",
                "-1",
                "--width",
                "100",
                "--height",
                "100",
            ]),
            Command::SetWindowGeometry {
                x: -1920,
                y: -1,
                ..
            }
        ));
    }

    fn parse_err(argv: &[&str]) -> clap::Error {
        let mut full = vec!["kwin-portal-bridge"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full).unwrap_err()
    }

    #[test]
    fn ax_commands_parse() {
        assert!(matches!(
            parse(&["ax-enable", "--holder-pid", "4242"]),
            Command::AxEnable { holder_pid: 4242 }
        ));
        assert!(matches!(
            parse(&["ax-restore", "--holder-pid", "1"]),
            Command::AxRestore { holder_pid: 1 }
        ));
        assert!(matches!(parse(&["ax-features"]), Command::AxFeatures));
        let Command::AxFind { window, ax } = parse(&[
            "ax-find",
            "--window",
            "{3f2a-uuid}",
            "--role",
            "AXButton",
            "--title-contains",
            "Save",
            "--all",
            "--include-hidden",
            "--max-nodes",
            "500",
            "--max-depth",
            "10",
        ]) else {
            panic!("expected ax-find");
        };
        assert_eq!(window, "{3f2a-uuid}");
        assert_eq!(ax.role.as_deref(), Some("AXButton"));
        assert_eq!(ax.title_contains.as_deref(), Some("Save"));
        assert!(ax.all && ax.include_hidden);
        assert_eq!((ax.max_nodes, ax.max_depth), (Some(500), Some(10)));

        let Command::AxFind { ax, .. } = parse(&["ax-find", "--window", "w"]) else {
            panic!("expected ax-find");
        };
        assert!(ax.role.is_none() && !ax.all && ax.max_nodes.is_none());
    }

    #[test]
    fn ax_find_takes_the_crate_flags() {
        let Command::AxFind { ax, .. } = parse(&[
            "ax-find",
            "--window",
            "w",
            "--window-ref",
            ":1.4/r",
            "--deadline-ms",
            "300",
            "--root-ref",
            ":1.4/e",
            "--scope",
            "v1|:1.4|/w|7",
            "--skeleton",
        ]) else {
            panic!("expected ax-find");
        };
        assert_eq!(ax.window_ref.as_deref(), Some(":1.4/r"));
        assert_eq!(ax.deadline_ms, Some(300));
        assert!(ax.skeleton);
        for argv in [
            &["ax-find", "--window", "w", "--root-ref", "r"][..],
            &["ax-find", "--window", "w", "--scope", "s"][..],
            &[
                "ax-find",
                "--window",
                "w",
                "--skeleton",
                "--role",
                "AXButton",
            ][..],
        ] {
            assert_eq!(parse_err(argv).exit_code(), 2, "{argv:?}");
        }
    }

    #[test]
    fn ax_action_takes_no_text_on_argv() {
        let Command::AxAction { ax } = parse(&[
            "ax-action",
            "--scope",
            "v1|:1.42|/org/a11y/atspi/accessible/1|4242",
            "--ref",
            ":1.42/org/a11y/atspi/accessible/5",
            "--action",
            "set-text",
        ]) else {
            panic!("expected ax-action");
        };
        assert_eq!(ax.scope, "v1|:1.42|/org/a11y/atspi/accessible/1|4242");
        assert_eq!(ax.element_ref, ":1.42/org/a11y/atspi/accessible/5");
        let request = ax.request(false, " hi\n".as_bytes()).unwrap();
        assert_eq!(request.action, cu_atspi::Action::SetText(" hi\n".into()));
        for kind in [
            "click",
            "focus",
            "ensure-checked",
            "ensure-unchecked",
            "ensure-expanded",
            "ensure-collapsed",
            "ensure-selected",
            "scroll-to",
            "set-value",
        ] {
            assert!(matches!(
                parse(&["ax-action", "--scope", "s", "--ref", "r", "--action", kind]),
                Command::AxAction { .. }
            ));
        }
        // set-value needs its number through --expect-json.
        let Command::AxAction { ax } = parse(&[
            "ax-action",
            "--scope",
            "s",
            "--ref",
            "r",
            "--action",
            "set-value",
        ]) else {
            panic!("expected ax-action");
        };
        assert!(ax.request(false, &b"42"[..]).unwrap_err().is_usage());
        // The text never travels on argv.
        for argv in [
            &[
                "ax-action",
                "--scope",
                "s",
                "--ref",
                "r",
                "--action",
                "set-text",
                "--text",
                "x",
            ][..],
            &[
                "ax-action",
                "--scope",
                "s",
                "--ref",
                "r",
                "--action",
                "type",
            ][..],
            &["ax-action", "--ref", "r", "--action", "click"][..],
            &["ax-enable"][..],
            &["ax-find"][..],
        ] {
            assert_eq!(parse_err(argv).exit_code(), 2, "{argv:?}");
        }
    }

    #[test]
    fn ax_features_list_is_the_crates() {
        let value: serde_json::Value = serde_json::from_str(&cu_atspi::features_json()).unwrap();
        let listed: Vec<&str> = value["ax_features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|feature| feature.as_str().unwrap())
            .collect();
        assert_eq!(listed, cu_atspi::features());
        assert_eq!(listed.len(), 14);
    }

    #[test]
    fn a_non_numeric_hyphen_value_is_still_a_usage_error() {
        let error = Cli::try_parse_from(["kwin-portal-bridge", "pointer-move", "--x", "--y", "5"])
            .unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }
}
