use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{sync::mpsc as std_mpsc, time::Duration};

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::remote_desktop::{RemoteDesktop, SelectDevicesOptions, StartOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions};
use ashpd::zbus::export::futures_core::Stream;
use ashpd::zbus::proxy::{CacheProperties, SignalStream};
use ashpd::{AppID, register_host_app};
use lamco_pipewire::{
    PipeWireThreadCommand, PipeWireThreadManager, PixelFormat, SourceType as PwSourceType,
    StreamConfig as PwStreamConfig, StreamInfo as PwStreamInfo, StreamInfo, VideoFrame,
};
use lamco_portal::{PortalConfig, PortalManager, PortalSessionHandle};

use crate::daemon::{SessionRequest, request};
use crate::error_kind::{ErrorKind, kinded};
use crate::model::{
    ButtonStateResult, CapturedFrame, ClipboardReadResult, ClipboardWriteResult,
    PortalActionResult, PortalSessionInfo, PortalStream, ScreenInfo, ScreenshotCapture,
    ScreenshotResult, StreamSelection, TypeActionResult,
};
use crate::settle::{Arrival, SETTLE_DEADLINE, SETTLE_QUIET, settle};
use crate::token_store::TokenStore;

/// How long PipeWire may take to answer a CreateStream command.
const CREATE_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a fresh stream may take to deliver its first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// Poll interval of the daemon's async PipeWire waits.
const PIPEWIRE_POLL: Duration = Duration::from_millis(5);
const DEFAULT_PORTAL_APP_ID: &str = "com.anthropic.Claude";
const PORTAL_APP_ID_ENV: &str = "KWIN_PORTAL_BRIDGE_APP_ID";

fn portal_app_id() -> String {
    std::env::var(PORTAL_APP_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PORTAL_APP_ID.to_string())
}

pub struct PortalBackend;
pub struct LivePortalSession {
    manager: PortalManager,
    session: PortalSessionHandle,
    restore_token: Option<String>,
    pipewire: Option<PersistentPipeWire>,
    held_buttons: HashSet<i32>,
    latest_frames: HashMap<u32, VideoFrame>,
    closed: Option<ClosedSignal>,
}

/// What `start_session` hands back.
struct StartedSession {
    manager: PortalManager,
    session: PortalSessionHandle,
    restore_token: Option<String>,
    /// `None` when subscribing failed (logged); the session still works, a
    /// stop from the screen-sharing indicator just goes unnoticed.
    closed: Option<ClosedSignal>,
}

/// `org.freedesktop.portal.Session::Closed` for one portal session: the
/// portal emits it when the session ends without us asking - the user
/// stopped sharing from Plasma's screen-sharing indicator, or the compositor
/// ended it. (Our own teardown never triggers it: xdg-desktop-portal does not
/// signal a Close called by the session's owner.)
///
/// ashpd's `Session::receive_closed` returns a stream that borrows the
/// session object, which lives inside lamco-portal's `PortalSessionHandle`
/// for the whole daemon lifetime and is used mutably by every request. This
/// subscribes to the same signal on the same connection (the portal sends it
/// to the session owner's unique name only) with an owned proxy, so the
/// watch can sit next to the session in the daemon loop.
pub struct ClosedSignal {
    _proxy: ashpd::zbus::Proxy<'static>,
    stream: Pin<Box<SignalStream<'static>>>,
}

impl ClosedSignal {
    pub(crate) async fn subscribe(
        connection: &ashpd::zbus::Connection,
        session: &ashpd::desktop::Session<RemoteDesktop>,
    ) -> Result<Self> {
        // `Session` serializes as its object path; the path accessor is
        // crate-private in ashpd.
        let path = match serde_json::to_value(session)
            .context("failed to read the portal session path")?
        {
            serde_json::Value::String(path) => path,
            other => bail!("unexpected portal session path {other}"),
        };
        let proxy: ashpd::zbus::Proxy<'static> = ashpd::zbus::proxy::Builder::new(connection)
            .destination("org.freedesktop.portal.Desktop")?
            .path(path)?
            .interface("org.freedesktop.portal.Session")?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("failed to open the portal Session proxy")?;
        let stream = proxy
            .receive_signal("Closed")
            .await
            .context("failed to subscribe to the portal Session.Closed signal")?;
        Ok(Self {
            _proxy: proxy,
            stream: Box::pin(stream),
        })
    }

    /// Resolves when the portal closes the session. A stream that ends (the
    /// bus connection itself went away) never resolves: that is not a stop
    /// by the user, and the session's requests fail on their own.
    pub async fn closed(&mut self) {
        let next = std::future::poll_fn(|cx| self.stream.as_mut().poll_next(cx)).await;
        if next.is_none() {
            std::future::pending::<()>().await;
        }
    }
}

struct PersistentPipeWire {
    manager: PipeWireThreadManager,
    active_streams: HashSet<u32>,
}

impl PortalBackend {
    pub fn new() -> Self {
        Self
    }

    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub async fn create_session(&self) -> Result<PortalSessionInfo> {
        request(SessionRequest::SessionInfo).await
    }

    pub async fn move_pointer_screen_point(
        &self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
    ) -> Result<PortalActionResult> {
        request(SessionRequest::MovePointerScreenPoint {
            screen: screen.clone(),
            x,
            y,
        })
        .await
    }

    pub async fn left_mouse_down(&self) -> Result<ButtonStateResult> {
        request(SessionRequest::LeftMouseDown).await
    }

    pub async fn left_mouse_up(&self) -> Result<ButtonStateResult> {
        request(SessionRequest::LeftMouseUp).await
    }

    pub async fn click_screen_point(
        &self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
        button: i32,
        count: u32,
        keycodes: &[i32],
    ) -> Result<PortalActionResult> {
        request(SessionRequest::ClickScreenPoint {
            screen: screen.clone(),
            x,
            y,
            button,
            count,
            keycodes: keycodes.to_vec(),
        })
        .await
    }

    pub async fn scroll_screen_point(
        &self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
        dx: f64,
        dy: f64,
    ) -> Result<PortalActionResult> {
        request(SessionRequest::ScrollScreenPoint {
            screen: screen.clone(),
            x,
            y,
            dx,
            dy,
        })
        .await
    }

    pub async fn drag_screen_points(
        &self,
        from_screen: &ScreenInfo,
        from_x: i32,
        from_y: i32,
        to_screen: &ScreenInfo,
        to_x: i32,
        to_y: i32,
    ) -> Result<PortalActionResult> {
        request(SessionRequest::DragScreenPoints {
            from_screen: from_screen.clone(),
            from_x,
            from_y,
            to_screen: to_screen.clone(),
            to_x,
            to_y,
        })
        .await
    }

    pub async fn key_sequence(&self, keycodes: &[i32], repeat: u32) -> Result<PortalActionResult> {
        request(SessionRequest::KeySequence {
            keycodes: keycodes.to_vec(),
            repeat,
        })
        .await
    }

    pub async fn type_text(&self, text: &str, delay_ms: u64) -> Result<TypeActionResult> {
        request(SessionRequest::TypeText {
            text: text.to_owned(),
            delay_ms,
        })
        .await
    }

    pub async fn read_clipboard(&self) -> Result<ClipboardReadResult> {
        request(SessionRequest::ReadClipboard).await
    }

    pub async fn write_clipboard(&self, text: &str) -> Result<ClipboardWriteResult> {
        request(SessionRequest::WriteClipboard {
            text: text.to_owned(),
        })
        .await
    }

    pub async fn hold_key_codes(
        &self,
        keycodes: &[i32],
        duration_ms: u64,
    ) -> Result<PortalActionResult> {
        request(SessionRequest::HoldKeyCodes {
            keycodes: keycodes.to_vec(),
            duration_ms,
        })
        .await
    }

    pub async fn capture_still_image(&self, screen: &ScreenInfo) -> Result<ScreenshotResult> {
        request(SessionRequest::CaptureStillFrame {
            screen: screen.clone(),
        })
        .await
    }

    pub async fn capture_zoom_image(
        &self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<ScreenshotCapture> {
        request(SessionRequest::CaptureZoom {
            screen: screen.clone(),
            x,
            y,
            w,
            h,
        })
        .await
    }

    pub async fn set_overlay_display(&self, display: Option<&str>) -> Result<serde_json::Value> {
        let value: serde_json::Value = request(SessionRequest::SetOverlayDisplay {
            display: display.map(ToOwned::to_owned),
        })
        .await?;
        Ok(value)
    }

    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub async fn capture_raw_frame_for_screen(&self, screen: &ScreenInfo) -> Result<CapturedFrame> {
        // This one-shot capture opens a portal session of its own; while the
        // user's stop stands, it must not.
        crate::stop_marker::refuse_if_stopped()?;
        let StartedSession {
            manager,
            session,
            restore_token,
            ..
        } = start_session().await?;
        let info = session_info(&session, restore_token);
        let target_stream = match_stream_to_screen(&info.streams, screen)?;
        let fd = dup_fd(session.pipewire_fd())?;
        let pw_stream = to_pipewire_stream(&target_stream);
        let frame_task =
            tokio::task::spawn_blocking(move || read_one_pipewire_frame(fd, pw_stream));

        let frame = frame_task
            .await
            .context("PipeWire frame worker task failed to join")??;

        manager.cleanup().await.ok();
        drop(session);

        Ok(CapturedFrame { frame })
    }
}

impl LivePortalSession {
    pub async fn open() -> Result<Self> {
        let StartedSession {
            manager,
            session,
            restore_token,
            closed,
        } = start_session().await?;
        Ok(Self {
            manager,
            session,
            restore_token,
            pipewire: None,
            held_buttons: HashSet::new(),
            latest_frames: HashMap::new(),
            closed,
        })
    }

    /// The session's Closed watch, once (the daemon loop owns it).
    pub fn take_closed_signal(&mut self) -> Option<ClosedSignal> {
        self.closed.take()
    }

    pub fn info(&self) -> PortalSessionInfo {
        session_info(&self.session, self.restore_token.clone())
    }

    pub fn drain_capture_backlog(&mut self) -> usize {
        match self.pipewire.as_mut() {
            Some(pipewire) => drain_pending_frames(&pipewire.manager, &mut self.latest_frames),
            None => 0,
        }
    }

    pub async fn shutdown(mut self) -> Result<()> {
        for button in self.held_buttons.clone() {
            self.manager
                .remote_desktop()
                .notify_pointer_button(self.session.ashpd_session(), button, false)
                .await
                .ok();
        }
        if let Some(mut pipewire) = self.pipewire.take() {
            pipewire.manager.shutdown().ok();
        }
        self.manager.cleanup().await.ok();
        drop(self.session);
        Ok(())
    }

    pub async fn left_mouse_down(&mut self) -> Result<ButtonStateResult> {
        let button = 272;
        if self.held_buttons.contains(&button) {
            bail!("left mouse button is already held");
        }

        self.manager
            .remote_desktop()
            .notify_pointer_button(self.session.ashpd_session(), button, true)
            .await
            .context("failed to press left mouse button through the portal")?;

        self.held_buttons.insert(button);

        Ok(ButtonStateResult {
            action: "left-mouse-down".to_owned(),
            button: "left".to_owned(),
            is_held: true,
            was_held: false,
        })
    }

    pub async fn left_mouse_up(&mut self) -> Result<ButtonStateResult> {
        let button = 272;
        let was_held = self.held_buttons.remove(&button);

        if was_held {
            self.manager
                .remote_desktop()
                .notify_pointer_button(self.session.ashpd_session(), button, false)
                .await
                .context("failed to release left mouse button through the portal")?;
        }

        Ok(ButtonStateResult {
            action: "left-mouse-up".to_owned(),
            button: "left".to_owned(),
            is_held: false,
            was_held,
        })
    }

    pub async fn click_screen_point(
        &mut self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
        button: i32,
        count: u32,
        keycodes: &[i32],
    ) -> Result<PortalActionResult> {
        if self.held_buttons.contains(&button) {
            bail!("button {button} is currently held by the session");
        }

        let info = self.info();
        let target_stream = match_stream_to_screen(&info.streams, screen)?;
        let (local_x, local_y) = local_stream_point(screen, &target_stream, x, y)?;

        self.manager
            .remote_desktop()
            .notify_pointer_motion_absolute(
                self.session.ashpd_session(),
                target_stream.stream.node_id,
                local_x,
                local_y,
            )
            .await
            .context("failed to move pointer before click")?;

        self.press_keycodes(keycodes).await?;

        let click_result = async {
            for _ in 0..count.max(1) {
                self.manager
                    .remote_desktop()
                    .notify_pointer_button(self.session.ashpd_session(), button, true)
                    .await
                    .context("failed to send pointer press through the portal")?;
                self.manager
                    .remote_desktop()
                    .notify_pointer_button(self.session.ashpd_session(), button, false)
                    .await
                    .context("failed to send pointer release through the portal")?;
            }

            Ok::<(), anyhow::Error>(())
        }
        .await;

        let release_result = self.release_keycodes(keycodes).await;
        click_result?;
        release_result?;

        Ok(PortalActionResult {
            action: "click".to_owned(),
            session: info,
            target_stream: Some(target_stream),
        })
    }

    pub async fn move_pointer_screen_point(
        &mut self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
    ) -> Result<PortalActionResult> {
        let info = self.info();
        let target_stream = match_stream_to_screen(&info.streams, screen)?;
        let (local_x, local_y) = local_stream_point(screen, &target_stream, x, y)?;

        self.manager
            .remote_desktop()
            .notify_pointer_motion_absolute(
                self.session.ashpd_session(),
                target_stream.stream.node_id,
                local_x,
                local_y,
            )
            .await
            .context("failed to move pointer through the portal")?;

        Ok(PortalActionResult {
            action: "mouse-move".to_owned(),
            session: info,
            target_stream: Some(target_stream),
        })
    }

    pub async fn scroll_screen_point(
        &mut self,
        screen: &ScreenInfo,
        x: i32,
        y: i32,
        dx: f64,
        dy: f64,
    ) -> Result<PortalActionResult> {
        let info = self.info();
        let target_stream = match_stream_to_screen(&info.streams, screen)?;
        let (local_x, local_y) = local_stream_point(screen, &target_stream, x, y)?;

        self.manager
            .remote_desktop()
            .notify_pointer_motion_absolute(
                self.session.ashpd_session(),
                target_stream.stream.node_id,
                local_x,
                local_y,
            )
            .await
            .context("failed to move pointer before scroll")?;

        self.manager
            .remote_desktop()
            .notify_pointer_axis(self.session.ashpd_session(), dx, dy)
            .await
            .context("failed to send scroll event through the portal")?;

        Ok(PortalActionResult {
            action: "scroll".to_owned(),
            session: info,
            target_stream: Some(target_stream),
        })
    }

    pub async fn key_sequence(
        &mut self,
        keycodes: &[i32],
        repeat: u32,
    ) -> Result<PortalActionResult> {
        for _ in 0..repeat.max(1) {
            self.press_keycodes(keycodes).await?;
            self.release_keycodes(keycodes).await?;
        }

        Ok(PortalActionResult {
            action: "key-sequence".to_owned(),
            session: self.info(),
            target_stream: None,
        })
    }

    pub async fn hold_key_codes(
        &mut self,
        keycodes: &[i32],
        duration_ms: u64,
    ) -> Result<PortalActionResult> {
        self.press_keycodes(keycodes).await?;

        tokio::time::sleep(Duration::from_millis(duration_ms)).await;

        self.release_keycodes(keycodes).await?;

        Ok(PortalActionResult {
            action: "hold-key".to_owned(),
            session: self.info(),
            target_stream: None,
        })
    }

    pub async fn type_text(&mut self, text: &str, delay_ms: u64) -> Result<TypeActionResult> {
        for ch in text.chars() {
            let keysym = char_to_keysym(ch)?;
            self.manager
                .remote_desktop()
                .notify_keyboard_keysym(self.session.ashpd_session(), keysym, true)
                .await
                .with_context(|| {
                    format!(
                        "failed to press keysym 0x{keysym:08X} for character {:?}",
                        ch
                    )
                })?;
            // tokio::time::sleep(Duration::from_millis(TYPE_KEY_PRESS_DELAY_MS)).await;
            self.manager
                .remote_desktop()
                .notify_keyboard_keysym(self.session.ashpd_session(), keysym, false)
                .await
                .with_context(|| {
                    format!(
                        "failed to release keysym 0x{keysym:08X} for character {:?}",
                        ch
                    )
                })?;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }

        Ok(TypeActionResult {
            action: "type".to_owned(),
            text: text.to_owned(),
            char_count: text.chars().count(),
        })
    }

    async fn press_keycodes(&self, keycodes: &[i32]) -> Result<()> {
        for &keycode in keycodes {
            self.manager
                .remote_desktop()
                .notify_keyboard_keycode(self.session.ashpd_session(), keycode, true)
                .await
                .with_context(|| format!("failed to press keycode {keycode} through the portal"))?;
        }

        Ok(())
    }

    async fn release_keycodes(&self, keycodes: &[i32]) -> Result<()> {
        for &keycode in keycodes.iter().rev() {
            self.manager
                .remote_desktop()
                .notify_keyboard_keycode(self.session.ashpd_session(), keycode, false)
                .await
                .with_context(|| {
                    format!("failed to release keycode {keycode} through the portal")
                })?;
        }

        Ok(())
    }

    pub async fn drag_screen_points(
        &mut self,
        from_screen: &ScreenInfo,
        from_x: i32,
        from_y: i32,
        to_screen: &ScreenInfo,
        to_x: i32,
        to_y: i32,
    ) -> Result<PortalActionResult> {
        if self.held_buttons.contains(&272) {
            bail!("left mouse button is currently held by the session");
        }

        let info = self.info();
        let from_stream = match_stream_to_screen(&info.streams, from_screen)?;
        let to_stream = match_stream_to_screen(&info.streams, to_screen)?;
        let (from_local_x, from_local_y) =
            local_stream_point(from_screen, &from_stream, from_x, from_y)?;
        let (to_local_x, to_local_y) = local_stream_point(to_screen, &to_stream, to_x, to_y)?;

        self.manager
            .remote_desktop()
            .notify_pointer_motion_absolute(
                self.session.ashpd_session(),
                from_stream.stream.node_id,
                from_local_x,
                from_local_y,
            )
            .await
            .context("failed to move pointer to drag start")?;

        self.manager
            .remote_desktop()
            .notify_pointer_button(self.session.ashpd_session(), 272, true)
            .await
            .context("failed to press left button for drag")?;

        let drag_result = async {
            self.manager
                .remote_desktop()
                .notify_pointer_motion_absolute(
                    self.session.ashpd_session(),
                    to_stream.stream.node_id,
                    to_local_x,
                    to_local_y,
                )
                .await
                .context("failed to move pointer to drag end")
        }
        .await;

        let release_result = self
            .manager
            .remote_desktop()
            .notify_pointer_button(self.session.ashpd_session(), 272, false)
            .await
            .context("failed to release left button after drag");

        drag_result?;
        release_result?;

        Ok(PortalActionResult {
            action: "drag".to_owned(),
            session: info,
            target_stream: Some(to_stream),
        })
    }

    pub async fn capture_screen_frame(&mut self, screen: &ScreenInfo) -> Result<CapturedFrame> {
        let info = self.info();
        let target_stream = match_stream_to_screen(&info.streams, screen)?;
        // Every wait below is async (polling the PipeWire channels), never a
        // blocking recv: the daemon serves one request at a time on its task,
        // and SIGTERM must be able to cancel a capture at its next await.
        {
            let pipewire = self.ensure_pipewire()?;
            ensure_pipewire_stream_async(pipewire, &target_stream).await?;
        }
        self.drain_capture_backlog();

        let node_id = target_stream.stream.node_id;
        let Self {
            pipewire,
            latest_frames,
            ..
        } = self;
        let manager = &pipewire
            .as_ref()
            .expect("pipewire initialized above")
            .manager;
        if let Some(stored) = latest_frames.get(&node_id).cloned() {
            // A running stream: wait for it to settle (see `crate::settle`) so
            // a capture right after an action shows the repaint, not the
            // pre-action frame; on a static screen the stored frame is used.
            let settled = settle(
                SETTLE_QUIET,
                SETTLE_DEADLINE,
                PIPEWIRE_POLL,
                || match manager.recv_frame_timeout(Duration::ZERO) {
                    Some(frame) if frame.frame_id == u64::from(node_id) => Arrival::Target(frame),
                    Some(frame) => {
                        let stream_id = u32::try_from(frame.frame_id).unwrap_or_default();
                        latest_frames.insert(stream_id, frame);
                        Arrival::Other
                    }
                    None => Arrival::Nothing,
                },
            )
            .await;
            let frame = match settled {
                Some(fresh) => {
                    latest_frames.insert(node_id, fresh.clone());
                    fresh
                }
                None => stored,
            };
            return Ok(CapturedFrame { frame });
        }

        let frame =
            recv_frame_for_stream_async(manager, latest_frames, node_id, FIRST_FRAME_TIMEOUT)
                .await?;
        latest_frames.insert(node_id, frame.clone());

        Ok(CapturedFrame { frame })
    }

    fn ensure_pipewire(&mut self) -> Result<&mut PersistentPipeWire> {
        if self.pipewire.is_none() {
            let fd = dup_fd(self.session.pipewire_fd().as_raw_fd())?;
            self.pipewire = Some(PersistentPipeWire {
                manager: PipeWireThreadManager::new(fd.into_raw_fd())?,
                active_streams: HashSet::new(),
            });
        }

        Ok(self
            .pipewire
            .as_mut()
            .expect("pipewire manager just initialized"))
    }
}

async fn start_session() -> Result<StartedSession> {
    let token_store = TokenStore::new()?;
    let saved_token = token_store.load().unwrap_or(None);
    // register_host_app("io.claude".parse()?).await?;

    let started = match try_start_session(saved_token.clone(), true).await {
        Ok(started) => started,
        Err(error) if is_persistence_rejection(&error) => try_start_session(None, false)
            .await
            .context("failed to create session after persistence fallback")?,
        Err(error) => return Err(error),
    };
    if let Some(ref token) = started.restore_token {
        token_store.save(token).ok();
    }
    Ok(started)
}

async fn try_start_session(
    restore_token: Option<String>,
    with_persistence: bool,
) -> Result<StartedSession> {
    let portal_app_id = portal_app_id();
    let app_id = AppID::try_from(portal_app_id.as_str()).context("invalid portal app id")?;
    if let Err(error) = register_host_app(app_id).await {
        let error_text = error.to_string();
        if error_text.contains("Connection already associated with an application ID") {
            eprintln!(
                "[kwin-portal-bridge] portal connection already has an application ID for {}; continuing",
                portal_app_id
            );
        } else {
            return Err(error).context("failed to register host app for portal session");
        }
    }

    // The session is built here with ashpd directly instead of through
    // `PortalManager::create_session`. Persistence of a COMBINED RemoteDesktop
    // + ScreenCast session may only be requested through
    // RemoteDesktop.SelectDevices (xdg-desktop-portal, ScreenCast.SelectSources:
    // "Setting persist_mode is only allowed for screen cast sessions.
    // Persistent remote desktop screen cast sessions can only be handled via
    // the Remote Desktop interface."). lamco-portal sends persist_mode and the
    // restore token to BOTH select calls; the portal frontend rejects the
    // SelectSources one with InvalidArgument, which used to land in the
    // "persistence rejected" fallback above and start the session without
    // persistence - on every Plasma version, so no restore token was ever
    // stored and the consent dialog came back for every session
    // (claude-desktop-extra #293, same defect as in gnome-portal-bridge).
    // `PortalManager` is kept for the `remote_desktop()` proxy the input
    // `notify_*` calls go through.
    let config = default_config();
    let manager = PortalManager::new(config.clone()).await?;
    let remote_desktop = RemoteDesktop::new()
        .await
        .context("failed to open the RemoteDesktop portal proxy")?;
    // RemoteDesktop portal v1 has no persistence API at all.
    let with_persistence = with_persistence && remote_desktop.version() >= 2;

    let session = remote_desktop
        .create_session(Default::default())
        .await
        .context("failed to create the RemoteDesktop portal session")?;
    // Subscribe before Start, so a stop right after the dialog is not missed.
    let closed = match ClosedSignal::subscribe(remote_desktop.connection(), &session).await {
        Ok(closed) => Some(closed),
        Err(error) => {
            eprintln!(
                "[kwin-portal-bridge] cannot watch the portal session for a stop by the user: \
                 {error:#}"
            );
            None
        }
    };
    let result = select_and_start(
        &remote_desktop,
        &config,
        &session,
        restore_token,
        with_persistence,
    )
    .await;
    match result {
        Ok((fd, streams, token)) => {
            let session_id = generate_session_id()?;
            let handle = PortalSessionHandle::new(
                session_id.clone(),
                fd.into_raw_fd(),
                streams,
                Some(session_id),
                session,
            );
            Ok(StartedSession {
                manager,
                session: handle,
                restore_token: token,
                closed,
            })
        }
        Err(error) => {
            // Close the half-built session so the portal does not keep stale
            // state around (a retry on the same connection would otherwise
            // fail with "Invalid state").
            session.close().await.ok();
            Err(error)
        }
    }
}

async fn select_and_start(
    remote_desktop: &RemoteDesktop,
    config: &PortalConfig,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    restore_token: Option<String>,
    with_persistence: bool,
) -> Result<(OwnedFd, Vec<lamco_portal::StreamInfo>, Option<String>)> {
    let mut devices = SelectDevicesOptions::default().set_devices(config.devices);
    if with_persistence {
        devices = devices
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(restore_token.as_deref());
    }
    remote_desktop
        .select_devices(session, devices)
        .await
        .context("RemoteDesktop.SelectDevices failed")?
        .response()
        .context("RemoteDesktop.SelectDevices was refused")?;

    // No persist_mode / restore_token here, by portal contract (see above).
    let screencast = Screencast::new()
        .await
        .context("failed to open the ScreenCast portal proxy")?;
    let sources = SelectSourcesOptions::default()
        .set_cursor_mode(config.cursor_mode)
        .set_sources(config.source_type)
        .set_multiple(config.allow_multiple);
    screencast
        .select_sources(session, sources)
        .await
        .context("ScreenCast.SelectSources failed")?
        .response()
        .context("ScreenCast.SelectSources was refused")?;

    // Start: shows the consent dialog unless the restore token is accepted.
    let selected = remote_desktop
        .start(session, None, StartOptions::default())
        .await
        .context("RemoteDesktop.Start failed")?
        .response()
        .context("RemoteDesktop.Start was refused (consent dialog declined or closed?)")?;
    let restore_token = selected.restore_token().map(str::to_owned);

    let streams: Vec<lamco_portal::StreamInfo> = selected
        .streams()
        .iter()
        .map(|stream| {
            let size = stream.size().unwrap_or((0, 0));
            lamco_portal::StreamInfo {
                node_id: stream.pipe_wire_node_id(),
                position: stream.position().unwrap_or((0, 0)),
                size: (
                    size.0.max(0).try_into().unwrap_or(0),
                    size.1.max(0).try_into().unwrap_or(0),
                ),
                source_type: lamco_portal::SourceType::Monitor,
            }
        })
        .collect();
    if streams.is_empty() {
        bail!("the portal session started with no screen streams");
    }

    let fd = screencast
        .open_pipe_wire_remote(session, Default::default())
        .await
        .context("ScreenCast.OpenPipeWireRemote failed")?;

    Ok((fd, streams, restore_token))
}

fn default_config() -> PortalConfig {
    PortalConfig {
        cursor_mode: CursorMode::Embedded,
        ..Default::default()
    }
}

fn generate_session_id() -> Result<String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX_EPOCH")?
        .as_millis();

    Ok(format!("kwin-portal-bridge-{timestamp}"))
}

fn session_info(session: &PortalSessionHandle, restore_token: Option<String>) -> PortalSessionInfo {
    PortalSessionInfo {
        session_id: session.session_id().to_owned(),
        pipewire_fd: session.pipewire_fd().as_raw_fd(),
        restore_token,
        remote_desktop_session: session.remote_desktop_session().map(ToOwned::to_owned),
        streams: session
            .streams()
            .iter()
            .map(|stream| PortalStream {
                node_id: stream.node_id,
                source_type: format!("{:?}", stream.source_type),
                position: [stream.position.0, stream.position.1],
                size: [
                    i32::try_from(stream.size.0).unwrap_or(i32::MAX),
                    i32::try_from(stream.size.1).unwrap_or(i32::MAX),
                ],
            })
            .collect(),
    }
}

fn to_pipewire_stream(stream: &StreamSelection) -> PwStreamInfo {
    PwStreamInfo {
        node_id: stream.stream.node_id,
        position: (stream.stream.position[0], stream.stream.position[1]),
        size: (
            u32::try_from(stream.stream.size[0]).unwrap_or_default(),
            u32::try_from(stream.stream.size[1]).unwrap_or_default(),
        ),
        source_type: match stream.stream.source_type.as_str() {
            "Window" => PwSourceType::Window,
            "Virtual" => PwSourceType::Virtual,
            _ => PwSourceType::Monitor,
        },
    }
}

fn read_one_pipewire_frame(fd: OwnedFd, stream_info: StreamInfo) -> Result<VideoFrame> {
    let manager = PipeWireThreadManager::new(fd.as_raw_fd())?;
    std::mem::forget(fd);
    let stream = StreamSelection {
        stream: PortalStream {
            node_id: stream_info.node_id,
            source_type: format!("{:?}", stream_info.source_type),
            position: [stream_info.position.0, stream_info.position.1],
            size: [
                i32::try_from(stream_info.size.0).unwrap_or(i32::MAX),
                i32::try_from(stream_info.size.1).unwrap_or(i32::MAX),
            ],
        },
    };
    let mut pipewire = PersistentPipeWire {
        manager,
        active_streams: HashSet::new(),
    };
    ensure_pipewire_stream(&mut pipewire, &stream)?;
    let frame = recv_frame_for_stream(
        &pipewire.manager,
        stream.stream.node_id,
        Duration::from_secs(10),
    )?;

    pipewire.manager.shutdown()?;
    Ok(frame)
}

fn char_to_keysym(ch: char) -> Result<i32> {
    let codepoint = u32::from(ch);
    let keysym = match ch {
        '\u{8}' => 0xFF08,
        '\t' => 0xFF09,
        '\n' | '\r' => 0xFF0D,
        '\u{1B}' => 0xFF1B,
        '\u{7F}' => 0xFFFF,
        _ if (0x20..=0x7E).contains(&codepoint) || (0xA0..=0xFF).contains(&codepoint) => codepoint,
        _ if codepoint <= 0x10_FFFF => 0x0100_0000 | codepoint,
        _ => bail!("character {:?} is outside the supported Unicode range", ch),
    };

    i32::try_from(keysym).context("keysym did not fit into i32")
}

type CreateStreamReply = std_mpsc::Receiver<lamco_pipewire::Result<()>>;

/// Ask the PipeWire thread to create `stream`; `None` when it already runs.
fn send_create_stream(
    pipewire: &mut PersistentPipeWire,
    stream: &StreamSelection,
) -> Result<Option<CreateStreamReply>> {
    if pipewire.active_streams.contains(&stream.stream.node_id) {
        return Ok(None);
    }

    let (response_tx, response_rx) = std_mpsc::sync_channel(1);
    let config = PwStreamConfig {
        name: format!("monitor-{}", stream.stream.node_id),
        width: u32::try_from(stream.stream.size[0]).unwrap_or_default(),
        height: u32::try_from(stream.stream.size[1]).unwrap_or_default(),
        framerate: 60,
        use_dmabuf: false,
        buffer_count: 3,
        preferred_format: Some(PixelFormat::BGRx),
        dmabuf_passthrough: false,
    };

    pipewire
        .manager
        .send_command(PipeWireThreadCommand::CreateStream {
            stream_id: stream.stream.node_id,
            node_id: stream.stream.node_id,
            config,
            response_tx,
        })?;
    Ok(Some(response_rx))
}

/// Bounded: a PipeWire thread that never answers must not wedge the daemon.
fn finish_create_stream(
    pipewire: &mut PersistentPipeWire,
    node_id: u32,
    reply: std::result::Result<lamco_pipewire::Result<()>, std_mpsc::RecvTimeoutError>,
) -> Result<()> {
    reply
        .map_err(|error| match error {
            std_mpsc::RecvTimeoutError::Timeout => anyhow::anyhow!(
                "PipeWire did not answer stream creation within {}s",
                CREATE_STREAM_TIMEOUT.as_secs()
            ),
            std_mpsc::RecvTimeoutError::Disconnected => {
                anyhow::anyhow!("PipeWire create-stream response channel closed")
            }
        })?
        .context("PipeWire rejected stream creation")?;
    pipewire.active_streams.insert(node_id);
    Ok(())
}

/// Blocking variant for the one-shot (daemon-less) capture thread.
fn ensure_pipewire_stream(
    pipewire: &mut PersistentPipeWire,
    stream: &StreamSelection,
) -> Result<()> {
    let Some(reply) = send_create_stream(pipewire, stream)? else {
        return Ok(());
    };
    let reply = reply.recv_timeout(CREATE_STREAM_TIMEOUT);
    finish_create_stream(pipewire, stream.stream.node_id, reply)
}

/// Async variant for the daemon (see `capture_screen_frame`).
async fn ensure_pipewire_stream_async(
    pipewire: &mut PersistentPipeWire,
    stream: &StreamSelection,
) -> Result<()> {
    let Some(reply) = send_create_stream(pipewire, stream)? else {
        return Ok(());
    };
    let deadline = std::time::Instant::now() + CREATE_STREAM_TIMEOUT;
    let reply = loop {
        match reply.try_recv() {
            Ok(result) => break Ok(result),
            Err(std_mpsc::TryRecvError::Disconnected) => {
                break Err(std_mpsc::RecvTimeoutError::Disconnected);
            }
            Err(std_mpsc::TryRecvError::Empty) if std::time::Instant::now() >= deadline => {
                break Err(std_mpsc::RecvTimeoutError::Timeout);
            }
            Err(std_mpsc::TryRecvError::Empty) => tokio::time::sleep(PIPEWIRE_POLL).await,
        }
    };
    finish_create_stream(pipewire, stream.stream.node_id, reply)
}

/// Async first-frame wait for the daemon: polls the frame channel, storing
/// other streams' frames instead of dropping them.
async fn recv_frame_for_stream_async(
    manager: &PipeWireThreadManager,
    latest_frames: &mut HashMap<u32, VideoFrame>,
    stream_id: u32,
    timeout: Duration,
) -> Result<VideoFrame> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        while let Some(frame) = manager.recv_frame_timeout(Duration::ZERO) {
            if frame.frame_id == u64::from(stream_id) {
                return Ok(frame);
            }
            let other = u32::try_from(frame.frame_id).unwrap_or_default();
            latest_frames.insert(other, frame);
        }
        if std::time::Instant::now() >= deadline {
            return Err(frame_timeout_error(manager, stream_id));
        }
        tokio::time::sleep(PIPEWIRE_POLL).await;
    }
}

fn recv_frame_for_stream(
    manager: &PipeWireThreadManager,
    stream_id: u32,
    timeout: Duration,
) -> Result<VideoFrame> {
    let deadline = std::time::Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }

        if let Some(frame) = manager.recv_frame_timeout(remaining.min(Duration::from_millis(500)))
            && frame.frame_id == u64::from(stream_id)
        {
            return Ok(frame);
        }
    }

    Err(frame_timeout_error(manager, stream_id))
}

fn frame_timeout_error(manager: &PipeWireThreadManager, stream_id: u32) -> anyhow::Error {
    let states = manager
        .drain_state_events()
        .into_iter()
        .map(|event| format!("stream {} -> {:?}", event.stream_id, event.state))
        .collect::<Vec<_>>();

    let states_suffix = if states.is_empty() {
        "no state events observed".to_owned()
    } else {
        format!("state events: {}", states.join(", "))
    };

    anyhow::anyhow!("timed out waiting for PipeWire frame on stream {stream_id} ({states_suffix})")
}

fn drain_pending_frames(
    manager: &PipeWireThreadManager,
    latest_frames: &mut HashMap<u32, VideoFrame>,
) -> usize {
    let mut drained = 0;
    while let Some(frame) = manager.recv_frame_timeout(Duration::from_millis(0)) {
        let stream_id = u32::try_from(frame.frame_id).unwrap_or_default();
        latest_frames.insert(stream_id, frame);
        drained += 1;
    }
    drained
}

fn dup_fd(raw_fd: i32) -> Result<OwnedFd> {
    let duplicated = unsafe { libc::dup(raw_fd) };
    if duplicated < 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to duplicate portal PipeWire file descriptor");
    }

    let owned = unsafe { OwnedFd::from_raw_fd(duplicated) };
    Ok(owned)
}

fn local_stream_point(
    screen: &ScreenInfo,
    target_stream: &StreamSelection,
    x: i32,
    y: i32,
) -> Result<(f64, f64)> {
    if !point_in_screen(screen, x, y) {
        bail!("point {x},{y} is outside display `{}` bounds", screen.id);
    }

    let local_x = x - screen.geometry.x;
    let local_y = y - screen.geometry.y;
    let logical_w = screen.geometry.width.max(1) as f64;
    let logical_h = screen.geometry.height.max(1) as f64;
    let stream_w = target_stream.stream.size[0].max(1) as f64;
    let stream_h = target_stream.stream.size[1].max(1) as f64;

    Ok((
        ((local_x as f64) / logical_w) * stream_w,
        ((local_y as f64) / logical_h) * stream_h,
    ))
}

fn is_persistence_rejection(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}");
    message.contains("cannot persist") || message.contains("InvalidArgument")
}

fn match_stream_to_screen(
    streams: &[PortalStream],
    screen: &ScreenInfo,
) -> Result<StreamSelection> {
    let logical_w = screen.geometry.width;
    let logical_h = screen.geometry.height;
    let scale = screen.scale.unwrap_or(1.0);
    let physical_w = ((logical_w as f64) * scale).round() as i32;
    let physical_h = ((logical_h as f64) * scale).round() as i32;

    // Both dimensions must match in the same coordinate space; mixing a
    // logical width with a physical height (possible under fractional
    // scaling) would accept the wrong stream and skew pointer coordinates.
    let exact = streams.iter().find(|stream| {
        stream.position[0] == screen.geometry.x
            && stream.position[1] == screen.geometry.y
            && ((stream.size[0] == logical_w && stream.size[1] == logical_h)
                || (stream.size[0] == physical_w && stream.size[1] == physical_h))
    });

    let fallback = streams.iter().find(|stream| {
        stream.position[0] == screen.geometry.x && stream.position[1] == screen.geometry.y
    });

    let chosen = exact
        .or(fallback)
        .ok_or_else(|| not_shared_error(streams, screen))?;

    Ok(StreamSelection {
        stream: chosen.clone(),
    })
}

/// The contract's exit-3 error for a monitor with no stream in the portal
/// session (the user did not share it in the consent dialog). The daemon only
/// sees the target screen, so shared streams are named by their PipeWire node.
fn not_shared_error(streams: &[PortalStream], screen: &ScreenInfo) -> anyhow::Error {
    let shared = streams
        .iter()
        .map(|stream| {
            format!(
                "stream-{} at {},{} {}x{}",
                stream.node_id,
                stream.position[0],
                stream.position[1],
                stream.size[0],
                stream.size[1]
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let g = &screen.geometry;
    kinded(
        ErrorKind::NotShared,
        format!(
            "monitor {} ({},{} {}x{}) is not shared in the portal session (shared: {shared})",
            screen.id, g.x, g.y, g.width, g.height
        ),
    )
}

pub fn point_in_screen(screen: &ScreenInfo, x: i32, y: i32) -> bool {
    x >= screen.geometry.x
        && x < screen.geometry.x.saturating_add(screen.geometry.width)
        && y >= screen.geometry.y
        && y < screen.geometry.y.saturating_add(screen.geometry.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error_kind::kind_of;
    use crate::model::Rect;

    fn screen(id: &str, x: i32, y: i32, width: i32, height: i32) -> ScreenInfo {
        ScreenInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            geometry: Rect {
                x,
                y,
                width,
                height,
            },
            scale: Some(1.0),
            refresh_millihz: None,
            is_active: false,
            is_primary: false,
        }
    }

    fn stream(node_id: u32, x: i32, y: i32, w: i32, h: i32) -> PortalStream {
        PortalStream {
            node_id,
            source_type: "monitor".to_owned(),
            position: [x, y],
            size: [w, h],
        }
    }

    #[test]
    fn a_shared_monitor_matches_its_stream() {
        let streams = [
            stream(41, 0, 0, 1920, 1080),
            stream(42, -1920, 0, 1920, 1080),
        ];
        let chosen = match_stream_to_screen(&streams, &screen("DP-2", -1920, 0, 1920, 1080))
            .unwrap()
            .stream;
        assert_eq!(chosen.node_id, 42);
    }

    #[test]
    fn an_unshared_monitor_is_the_contract_not_shared_error() {
        let streams = [stream(41, 0, 0, 1920, 1080)];
        let error = match_stream_to_screen(&streams, &screen("DP-2", -1920, -240, 1920, 1200))
            .err()
            .unwrap();
        assert_eq!(kind_of(&error), Some(ErrorKind::NotShared));
        assert_eq!(
            format!("{error:#}"),
            "monitor DP-2 (-1920,-240 1920x1200) is not shared in the portal session \
             (shared: stream-41 at 0,0 1920x1080)"
        );
    }
}
