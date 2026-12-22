//! Pressing Ctrl+V: a RemoteDesktop portal session of its own, for the
//! keyboard only. It never captures the screen, draws no glow and does not
//! touch the Computer Use session or its remembered permission.
//!
//! Plasma asks once ("Allow restoring" is offered); the token it returns makes
//! later starts silent. The session is opened right after the start, because the
//! dialog takes the keyboard focus.
//!
//! A session that failed to open, or was lost with the portal (an update, a
//! crash), is opened again by the next paste or `recheck`. During a paste only
//! with a remembered permission, so without a question, and only within the time
//! that the paste has; the attempt is given up then.

use std::cell::RefCell;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::remote_desktop::{
    DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::{PersistMode, ResponseError};
use ashpd::zbus::proxy::SignalStream;
use ashpd::zbus::{self, Connection};
use ashpd::{AppID, register_host_app_with_connection};
use tokio::sync::mpsc as tmpsc;

use super::layout::Chord;
use crate::portal::ClosedSignal;
use crate::token_store::TokenStore;

/// Limit for each of the four key events of a paste.
const STEP: Duration = Duration::from_millis(400);
const CLOSE: Duration = Duration::from_millis(500);
/// How long KDE's part of the portal may take to say that it is alive.
const ALIVE: Duration = Duration::from_millis(400);
/// The calls before the question to the user, all together. A portal that dies
/// in between never answers.
const PREPARE: Duration = Duration::from_secs(5);
/// How much longer a silent opening may go on when nobody waits for it any
/// more. The portal takes the old token at the start and hands out the new one
/// at the end: cut off in between, the user would be asked again.
const GRACE: Duration = Duration::from_millis(1000);
/// "Is the interface there at all?" after a failure.
const LOOK: Duration = Duration::from_millis(500);
const PORTAL: &str = "org.freedesktop.portal.Desktop";
/// KDE's part of it. The portal does not tell when a key press was lost
/// because this one is gone.
const BACKEND: &str = "org.freedesktop.impl.portal.desktop.kde";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// `caps.paste`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// Before `activate`: nobody asked.
    Unknown,
    /// The permission is being restored, or the dialog is open.
    Starting,
    Ready,
    Denied,
    /// The user or the desktop ended the session.
    Closed,
    /// It could not be opened, or was lost. The next paste or `recheck` tries
    /// again.
    Failed(String),
    /// This desktop has no way to press keys for a program.
    Missing,
}

impl Access {
    pub fn as_str(&self) -> &'static str {
        match self {
            Access::Unknown => "unknown",
            Access::Starting => "starting",
            Access::Ready => "ready",
            Access::Denied | Access::Closed => "denied",
            Access::Failed(_) | Access::Missing => "failed",
        }
    }

    fn problem(&self) -> Option<String> {
        Some(match self {
            Access::Ready => return None,
            Access::Unknown | Access::Starting => "the keyboard permission is not given yet".into(),
            Access::Denied => "the keyboard permission was denied".into(),
            Access::Closed => "the keyboard permission was withdrawn".into(),
            Access::Failed(e) => format!("no keyboard permission: {e}"),
            Access::Missing => "the desktop offers no keyboard control".into(),
        })
    }
}

type Answer = mpsc::Sender<Result<()>>;

enum Cmd {
    Paste(Chord, Instant, Answer),
    /// Be ready for a paste by this time, without a question to the user.
    Ensure(Instant, Answer),
    /// Try again after a failure.
    Retry,
    /// Ask for the permission again.
    Reopen,
    Quit,
}

pub struct Paster {
    cmds: tmpsc::UnboundedSender<Cmd>,
    access: Arc<Mutex<Access>>,
    done: mpsc::Receiver<()>,
}

impl Paster {
    /// `changed` is called after every change of [`Paster::access`].
    ///
    /// A user who said no is not asked again at every start: `access` is then
    /// `Denied` until [`Paster::reopen`].
    pub fn start(app_id: &str, changed: impl Fn() + Send + 'static) -> Result<Self> {
        let first = first_access(app_id);
        let (cmds, rx) = tmpsc::unbounded_channel();
        let (done_tx, done) = mpsc::channel();
        let access = Arc::new(Mutex::new(first));
        let (shared, app_id) = (access.clone(), app_id.to_owned());
        std::thread::Builder::new()
            .name("portal".into())
            .spawn(move || {
                let set = move |a: Access| {
                    if let Some(p) = a.problem() {
                        super::log(p);
                    }
                    *shared.lock().unwrap_or_else(|p| p.into_inner()) = a;
                    changed();
                };
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(serve(&app_id, rx, &set)),
                    Err(e) => set(Access::Failed(e.to_string())),
                }
                let _ = done_tx.send(());
            })?;
        Ok(Self { cmds, access, done })
    }

    pub fn access(&self) -> Access {
        self.access
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Before `until`, press the two keys in whatever has the keyboard focus.
    pub fn paster(&self) -> impl Fn(Chord, Instant) -> Result<()> + Send + 'static {
        let cmds = self.cmds.clone();
        move |key, until| {
            let (tx, rx) = mpsc::channel();
            cmds.send(Cmd::Paste(key, until, tx))
                .map_err(|_| anyhow!("the keyboard permission is gone"))?;
            rx.recv_timeout(ALIVE + STEP * 4 + CLOSE + Duration::from_millis(200))
                .map_err(|_| anyhow!("the desktop did not take the key press in time"))?
        }
    }

    /// Returns once keys can be pressed, `Err` when that is not so by `until`.
    pub fn ready(&self) -> impl Fn(Instant) -> Result<()> + Send + 'static {
        let cmds = self.cmds.clone();
        move |until| {
            let (tx, rx) = mpsc::channel();
            cmds.send(Cmd::Ensure(until, tx))
                .map_err(|_| anyhow!("the keyboard permission is gone"))?;
            // The answer comes at `until` at the latest.
            let limit = until.saturating_duration_since(Instant::now()) + CLOSE;
            rx.recv_timeout(limit)
                .map_err(|_| anyhow!("the keyboard permission is not given yet"))?
        }
    }

    /// Open the session again if it failed. Not after a "no" of the user.
    pub fn retry(&self) {
        let mut access = self.access.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*access, Access::Failed(_) | Access::Missing) {
            *access = Access::Starting;
            let _ = self.cmds.send(Cmd::Retry);
        }
    }

    /// Ask for the permission again after it was denied, withdrawn or failed:
    /// opens the desktop's dialog.
    pub fn reopen(&self) {
        *self.access.lock().unwrap_or_else(|p| p.into_inner()) = Access::Starting;
        let _ = self.cmds.send(Cmd::Reopen);
    }

    /// Close the session (also while the dialog is open). `false`: the portal
    /// did not confirm in time; it ends with this process's bus connection.
    pub fn stop(&self) -> bool {
        let _ = self.cmds.send(Cmd::Quit);
        self.done
            .recv_timeout(GRACE + CLOSE + Duration::from_millis(200))
            .is_ok()
    }
}

type Session = ashpd::desktop::Session<RemoteDesktop>;

async fn serve(app_id: &str, mut rx: tmpsc::UnboundedReceiver<Cmd>, set: &impl Fn(Access)) {
    let store = TokenStore::quick_write(app_id).ok();
    // Remembers the answer before anyone hears of it.
    let set = |a: Access| {
        let denied = match a {
            Access::Denied => Some(true),
            Access::Ready => Some(false),
            _ => None,
        };
        if let (Some(d), Some(s)) = (denied, &store)
            && let Err(e) = s.set_denied(d)
        {
            super::log(format!("{e:#}"));
        }
        set(a);
    };
    let mut how = Open::Asking;
    if first_access(app_id) == Access::Denied {
        match without_session(&mut rx, &Access::Denied, || false).await {
            Some(h) => how = h,
            None => return,
        }
    }
    let can_be_silent = || {
        store
            .as_ref()
            .is_some_and(|s| matches!(s.load(), Ok(Some(_))))
    };
    loop {
        let Some(state) = session(app_id, &mut rx, &set, how, can_be_silent).await else {
            return;
        };
        set(state.clone());
        match without_session(&mut rx, &state, can_be_silent).await {
            Some(h) => how = h,
            None => return,
        }
        set(Access::Starting);
    }
}

/// How a session is opened.
enum Open {
    /// The user is, or may be, asked.
    Asking,
    /// For a paste: given up at this time.
    For(Instant, Answer),
}

/// What is known without asking: the user said no before, or nothing.
pub fn first_access(app_id: &str) -> Access {
    match TokenStore::quick_write(app_id) {
        Ok(s) if s.is_denied() => Access::Denied,
        _ => Access::Starting,
    }
}

fn refuse(tx: &Answer, why: &Access) {
    let _ = tx.send(Err(anyhow!(why.problem().unwrap_or_default())));
}

/// Without a session: wait for a reason to open one. `None`: the end.
async fn without_session(
    rx: &mut tmpsc::UnboundedReceiver<Cmd>,
    state: &Access,
    can_be_silent: impl Fn() -> bool,
) -> Option<Open> {
    let failed = matches!(state, Access::Failed(_) | Access::Missing);
    loop {
        match rx.recv().await {
            Some(Cmd::Ensure(until, tx)) if failed && can_be_silent() => {
                return Some(Open::For(until, tx));
            }
            Some(Cmd::Paste(_, _, tx) | Cmd::Ensure(_, tx)) => refuse(&tx, state),
            Some(Cmd::Retry) if failed => return Some(Open::Asking),
            Some(Cmd::Retry) => {}
            Some(Cmd::Reopen) => return Some(Open::Asking),
            Some(Cmd::Quit) | None => return None,
        }
    }
}

/// Run `opening` while commands come in. `Err(None)`: the end. `Err(Some)`: it
/// took longer than the paste can wait.
async fn while_opening<T>(
    opening: impl Future<Output = Result<T>>,
    rx: &mut tmpsc::UnboundedReceiver<Cmd>,
    how: Open,
    can_be_silent: impl Fn() -> bool,
) -> std::result::Result<Result<T>, Option<Access>> {
    tokio::pin!(opening);
    let (mut limit, mut waiting) = match how {
        Open::Asking => (None, Vec::new()),
        Open::For(until, tx) => (Some(until + GRACE), vec![(until, tx)]),
    };
    let mut quit = false;
    let result = loop {
        let next = waiting.iter().map(|(t, _)| *t).chain(limit).min();
        let time = async {
            match next {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = &mut opening => break Ok(r),
            () = time => {
                let now = Instant::now();
                waiting.retain(|(t, tx)| {
                    let late = *t <= now;
                    if late {
                        refuse(tx, &Access::Starting);
                    }
                    !late
                });
                if limit.is_some_and(|t| t <= now) {
                    if quit {
                        break Err(None);
                    }
                    break Err(Some(Access::Failed("the portal did not answer in time".into())));
                }
            }
            cmd = rx.recv(), if !quit => match cmd {
                // Silent, so it takes a moment only.
                Some(Cmd::Ensure(until, tx)) if can_be_silent() => waiting.push((until, tx)),
                Some(Cmd::Paste(_, _, tx) | Cmd::Ensure(_, tx)) => {
                    refuse(&tx, &Access::Starting);
                }
                // It is being opened already.
                Some(Cmd::Reopen | Cmd::Retry) => {}
                Some(Cmd::Quit) | None => {
                    // A dialog is closed at once.
                    if !can_be_silent() {
                        break Err(None);
                    }
                    quit = true;
                    limit = Some(Instant::now() + GRACE);
                }
            },
        }
    };
    let result = if quit { Err(None) } else { result };
    for (_, tx) in waiting {
        let _ = tx.send(match &result {
            Ok(Ok(_)) => Ok(()),
            _ => Err(anyhow!("the keyboard permission could not be restored")),
        });
    }
    result
}

/// One session from the opening to its end; how it ended. `None`: the program
/// ends.
async fn session(
    app_id: &str,
    rx: &mut tmpsc::UnboundedReceiver<Cmd>,
    set: &impl Fn(Access),
    how: Open,
    can_be_silent: impl Fn() -> bool,
) -> Option<Access> {
    // A connection of its own: ashpd's shared one lives and dies with the
    // runtime that used it first, and `activate` can come more than once.
    let bus = RefCell::new(None);
    let opening = async {
        let conn = Connection::session().await.context("no session bus")?;
        *bus.borrow_mut() = Some(conn.clone());
        open(app_id, conn).await
    };
    let opened = while_opening(opening, rx, how, can_be_silent).await;
    let bus = bus.into_inner();
    let end = match opened {
        Ok(Ok(opened)) => {
            set(Access::Ready);
            serve_session(opened, rx, set).await
        }
        Ok(Err(e)) if is_denied(&e) => Some(Access::Denied),
        Ok(Err(e)) => {
            let missing = match &bus {
                Some(b) => is_missing(b).await,
                None => false,
            };
            // Said once: `problem` does not carry the reason then.
            Some(if missing {
                super::log(format!("{e:#}"));
                Access::Missing
            } else {
                Access::Failed(format!("{e:#}"))
            })
        }
        Err(end) => end,
    };
    // Also closes a dialog that is still open.
    if let Some(b) = bus {
        let _ = tokio::time::timeout(CLOSE, b.close()).await;
    }
    end
}

async fn serve_session(
    (proxy, session, mut closed, mut owner): Opened,
    rx: &mut tmpsc::UnboundedReceiver<Cmd>,
    set: &impl Fn(Access),
) -> Option<Access> {
    loop {
        let ended = async {
            match closed.as_mut() {
                Some(c) => c.closed().await,
                None => std::future::pending().await,
            }
        };
        let gone = async {
            match owner.as_mut() {
                Some(o) => o.lost().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // First: a portal that ends can close its sessions as well.
            biased;
            () = gone => return Some(Access::Failed("the portal was restarted".into())),
            () = ended => return Some(Access::Closed),
            cmd = rx.recv() => match cmd {
                Some(Cmd::Paste(key, until, tx)) => {
                    let done = if hangs(proxy.connection()).await {
                        Pressed::Failed(anyhow!("KDE's portal does not answer"))
                    } else {
                        press_both(&PortalKeys(&proxy, &session), key, STEP, until).await
                    };
                    let end = done.end();
                    if end.is_some() {
                        // A key may still be down for the whole desktop: the
                        // end of the session releases it.
                        close(&session).await;
                    }
                    let _ = tx.send(done.result());
                    if end.is_some() {
                        return end;
                    }
                }
                Some(Cmd::Ensure(_, tx)) => drop(tx.send(Ok(()))),
                Some(Cmd::Reopen | Cmd::Retry) => set(Access::Ready),
                Some(Cmd::Quit) | None => {
                    close(&session).await;
                    return None;
                }
            },
        }
    }
}

/// Changes of the owner of [`PORTAL`] and [`BACKEND`].
struct Owners([SignalStream<'static>; 2]);

impl Owners {
    async fn watch(bus: &Connection) -> Result<Self> {
        const DBUS: &str = "org.freedesktop.DBus";
        let proxy: zbus::Proxy<'static> = zbus::proxy::Builder::new(bus)
            .destination(DBUS)?
            .path("/org/freedesktop/DBus")?
            .interface(DBUS)?
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        let of = async |name| {
            proxy
                .receive_signal_with_args("NameOwnerChanged", &[(0, name)])
                .await
        };
        Ok(Self([of(PORTAL).await?, of(BACKEND).await?]))
    }

    /// Resolves when one of the processes is gone. Its start is no loss, and
    /// with the connection gone nothing is known.
    async fn lost(&mut self) {
        use zbus::export::futures_core::Stream;
        std::future::poll_fn(|cx| {
            for stream in &mut self.0 {
                while let Poll::Ready(Some(m)) = Pin::new(&mut *stream).poll_next(cx) {
                    let owners = m.body().deserialize::<(String, String, String)>();
                    if owners.is_ok_and(|(_, old, _)| !old.is_empty()) {
                        return Poll::Ready(());
                    }
                }
            }
            Poll::Pending
        })
        .await;
    }
}

/// The portal answers for [`BACKEND`] at once, also while that hangs. The keys
/// would then wait and be pressed whenever it goes on, in whatever window.
async fn hangs(bus: &Connection) -> bool {
    let peer = Some("org.freedesktop.DBus.Peer");
    let ask = bus.call_method(Some(BACKEND), PORTAL_PATH, peer, "Ping", &());
    // Any answer will do, also an error.
    tokio::time::timeout(ALIVE, ask).await.is_err()
}

/// Does the portal say that it has no such interface? No answer is no "no".
async fn is_missing(bus: &Connection) -> bool {
    let args = ("org.freedesktop.portal.RemoteDesktop", "version");
    let ask = bus.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &args,
    );
    match tokio::time::timeout(LOOK, ask).await {
        Ok(Err(zbus::Error::MethodError(name, ..))) => says_missing(Some(name.as_str())),
        _ => false,
    }
}

/// D-Bus errors for "there is no such interface".
pub fn says_missing(error: Option<&str>) -> bool {
    matches!(
        error,
        Some(
            "org.freedesktop.DBus.Error.InvalidArgs"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownProperty"
                | "org.freedesktop.DBus.Error.UnknownMethod"
        )
    )
}

fn is_denied(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<ashpd::Error>(),
            Some(ashpd::Error::Response(ResponseError::Cancelled))
        )
    })
}

type Opened = (RemoteDesktop, Session, Option<ClosedSignal>, Option<Owners>);

async fn open(app_id: &str, bus: Connection) -> Result<Opened> {
    let id = AppID::try_from(app_id).context("invalid app id")?;
    let store = TokenStore::quick_write(app_id)?;
    let token = store.load().unwrap_or(None);
    let mut owner = Owners::watch(&bus)
        .await
        .inspect_err(|e| super::log(format!("the portal is not watched: {e:#}")))
        .ok();
    let prepare = async {
        if let Err(e) = register_host_app_with_connection(bus.clone(), id).await {
            // The dialog then names no app; the permission works the same.
            super::log(format!("the portal does not know {app_id}: {e}"));
        }
        let proxy = RemoteDesktop::with_connection(bus.clone())
            .await
            .context("no RemoteDesktop portal")?;
        let session = proxy
            .create_session(Default::default())
            .await
            .context("the portal opened no session")?;
        Ok::<_, anyhow::Error>((proxy, session))
    };
    let (proxy, session) = tokio::time::timeout(PREPARE, prepare)
        .await
        .map_err(|_| anyhow!("the portal did not answer"))??;
    // Before Start, so a stop right after the dialog is not missed.
    let closed = ClosedSignal::subscribe(proxy.connection(), &session)
        .await
        .inspect_err(|e| super::log(format!("the portal session is not watched: {e:#}")))
        .ok();
    let started = async {
        let mut devices = SelectDevicesOptions::default()
            .set_devices(ashpd::enumflags2::BitFlags::from(DeviceType::Keyboard));
        if proxy.version() >= 2 {
            devices = devices
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref());
        }
        proxy.select_devices(&session, devices).await?.response()?;
        let got = proxy
            .start(&session, None, StartOptions::default())
            .await?
            .response()?;
        if !got.devices().contains(DeviceType::Keyboard) {
            bail!("the keyboard was not allowed");
        }
        Ok(got.restore_token().map(str::to_owned))
    };
    let gone = async {
        match owner.as_mut() {
            Some(o) => o.lost().await,
            None => std::future::pending().await,
        }
    };
    // Without a limit: the user is reading the question.
    let started = tokio::select! {
        r = started => r,
        () = gone => Err(anyhow!("the portal was restarted")),
    };
    match started {
        Ok(token) => {
            if let Some(t) = token
                && let Err(e) = store.save(&t)
            {
                super::log(format!("the permission will be asked for again: {e:#}"));
            }
            Ok((proxy, session, closed, owner))
        }
        Err(e) => {
            let _ = session.close().await;
            Err(e)
        }
    }
}

async fn close(session: &Session) {
    match tokio::time::timeout(CLOSE, session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => super::log(format!("closing the portal session: {e}")),
        Err(_) => super::log("closing the portal session: no answer"),
    }
}

/// Where key events go.
trait Keyboard {
    async fn key(&self, code: i32, state: KeyState) -> Result<()>;
}

struct PortalKeys<'a>(&'a RemoteDesktop, &'a Session);

impl Keyboard for PortalKeys<'_> {
    async fn key(&self, code: i32, state: KeyState) -> Result<()> {
        self.0
            .notify_keyboard_keycode(self.1, code, state, Default::default())
            .await
            .context("the desktop refused the key press")
    }
}

#[derive(Debug)]
enum Pressed {
    Done,
    /// Not pressed (or not surely), but nothing is left down.
    Failed(anyhow::Error),
    /// A release was not confirmed: the key may still be down.
    Stuck,
}

impl Pressed {
    /// What it means for the session. Every failure ends it: a portal that was
    /// restarted refuses each key, and a new session is what helps.
    fn end(&self) -> Option<Access> {
        match self {
            Pressed::Done => None,
            Pressed::Failed(e) => Some(Access::Failed(format!("{e:#}"))),
            Pressed::Stuck => Some(Access::Failed(
                "the desktop did not confirm the release of a key".into(),
            )),
        }
    }

    fn result(self) -> Result<()> {
        match self {
            Pressed::Done => Ok(()),
            Pressed::Failed(e) => Err(e),
            Pressed::Stuck => Err(anyhow!("the desktop did not confirm the release of a key")),
        }
    }
}

/// The modifier, the key, and back. Every event has its own limit and both releases are sent
/// whatever happened before: an event without an answer may still arrive.
/// The key is not pressed after `until`.
async fn press_both(
    keyboard: &impl Keyboard,
    chord: Chord,
    step: Duration,
    until: Instant,
) -> Pressed {
    let Chord { modifier, key } = chord;
    let send = async |code, state| {
        tokio::time::timeout(step, keyboard.key(code, state))
            .await
            .unwrap_or_else(|_| Err(anyhow!("the portal did not answer")))
    };
    let first = send(modifier, KeyState::Pressed).await;
    let mut released = true;
    let pressed = match first {
        Ok(()) if Instant::now() > until => Err(anyhow!("it took too long")),
        Ok(()) => {
            let v = send(key, KeyState::Pressed).await;
            released &= send(key, KeyState::Released).await.is_ok();
            v
        }
        e => e,
    };
    released &= send(modifier, KeyState::Released).await.is_ok();
    match (released, pressed) {
        (false, _) => Pressed::Stuck,
        (true, Ok(())) => Pressed::Done,
        (true, Err(e)) => Pressed::Failed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL_V: Chord = Chord {
        modifier: 29,
        key: 47,
    };

    /// Records the events; the one with index `stall` is never answered, the
    /// one with index `refuse` fails.
    #[derive(Default)]
    struct Fake {
        seen: std::cell::RefCell<Vec<(i32, bool)>>,
        stall: Option<usize>,
        refuse: Option<usize>,
    }

    impl Keyboard for Fake {
        async fn key(&self, code: i32, state: KeyState) -> Result<()> {
            let n = self.seen.borrow().len();
            let down = matches!(state, KeyState::Pressed);
            self.seen.borrow_mut().push((code, down));
            if self.stall == Some(n) {
                std::future::pending::<()>().await;
            }
            if self.refuse == Some(n) {
                bail!("refused");
            }
            Ok(())
        }
    }

    #[test]
    fn a_late_key_is_not_pressed() {
        let fake = Fake::default();
        let past = Instant::now().checked_sub(STEP).unwrap();
        let end = on_runtime(press_both(&fake, CTRL_V, STEP, past));
        assert!(matches!(end, Pressed::Failed(_)), "{end:?}");
        let ctrl = CTRL_V.modifier;
        assert_eq!(*fake.seen.borrow(), [(ctrl, true), (ctrl, false)]);
    }

    fn press(fake: &Fake) -> Pressed {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(press_both(
                fake,
                CTRL_V,
                Duration::from_millis(20),
                Instant::now() + STEP * 9,
            ))
    }

    #[test]
    fn both_keys_are_released_wherever_the_portal_stalls() {
        const CTRL: i32 = CTRL_V.modifier;
        let all = [(CTRL, true), (47, true), (47, false), (CTRL, false)];
        let ok = Fake::default();
        assert!(matches!(press(&ok), Pressed::Done));
        assert_eq!(*ok.seen.borrow(), all);
        for n in 0..4 {
            for stall in [true, false] {
                let f = Fake {
                    stall: stall.then_some(n),
                    refuse: (!stall).then_some(n),
                    ..Fake::default()
                };
                let got = press(&f);
                let seen = f.seen.borrow();
                // Without Ctrl, V is not pressed; Ctrl is released anyway.
                let want: &[_] = if n == 0 { &[all[0], all[3]] } else { &all };
                assert_eq!(*seen, want, "event {n}");
                // (With two events only, index 1 is not reached for n == 0.)
                match n {
                    0 | 1 => assert!(matches!(got, Pressed::Failed(_)), "{n}: {got:?}"),
                    _ => assert!(matches!(got, Pressed::Stuck), "{n}: {got:?}"),
                }
            }
        }
    }

    #[test]
    fn access_states() {
        assert_eq!(Access::Ready.problem(), None);
        for a in [
            Access::Starting,
            Access::Denied,
            Access::Closed,
            Access::Failed("x".into()),
            Access::Missing,
        ] {
            assert!(a.problem().is_some());
        }
        assert_eq!(Access::Closed.as_str(), "denied");
        let e = anyhow::Error::from(ashpd::Error::Response(ResponseError::Cancelled));
        assert!(is_denied(&e.context("start")));
        assert!(!is_denied(&anyhow!("other")));
    }

    fn on_runtime<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn ensure(ms: u64) -> (Cmd, mpsc::Receiver<Result<()>>) {
        let (tx, rx) = mpsc::channel();
        let until = Instant::now() + Duration::from_millis(ms);
        (Cmd::Ensure(until, tx), rx)
    }

    #[test]
    fn a_failed_key_press_ends_the_session() {
        assert_eq!(Pressed::Done.end(), None);
        for p in [Pressed::Failed(anyhow!("refused")), Pressed::Stuck] {
            let end = p.end().unwrap();
            assert!(matches!(end, Access::Failed(_)), "{end:?}: not a \"no\"");
        }
    }

    #[test]
    fn the_next_paste_opens_a_lost_session_again() {
        let next = |state: Access, silent: bool, cmds: Vec<Cmd>| {
            let (tx, mut rx) = tmpsc::unbounded_channel();
            for c in cmds {
                tx.send(c).ok().unwrap();
            }
            drop(tx);
            on_runtime(without_session(&mut rx, &state, || silent))
        };
        let lost = || Access::Failed("the portal was restarted".into());
        let (cmd, _rx) = ensure(100);
        assert!(matches!(next(lost(), true, vec![cmd]), Some(Open::For(..))));
        // Without a remembered permission there would be a question: not
        // during an insert, but when the user looks again.
        let (cmd, rx) = ensure(100);
        let open = next(lost(), false, vec![cmd, Cmd::Retry]);
        assert!(matches!(open, Some(Open::Asking)));
        assert!(rx.recv().unwrap().is_err());
        // A "no" is only taken back by the user.
        for no in [Access::Denied, Access::Closed] {
            let (cmd, rx) = ensure(100);
            assert!(next(no.clone(), true, vec![cmd, Cmd::Retry]).is_none());
            assert!(rx.recv().unwrap().is_err());
            let open = next(no, true, vec![Cmd::Reopen]);
            assert!(matches!(open, Some(Open::Asking)));
        }
    }

    #[test]
    fn a_paste_waits_for_the_opening_but_not_for_ever() {
        let run = |takes: u64, how: Open, cmds: Vec<Cmd>, silent: bool| {
            let (tx, mut rx) = tmpsc::unbounded_channel();
            for c in cmds {
                tx.send(c).ok().unwrap();
            }
            on_runtime(async {
                let opening = async {
                    tokio::time::sleep(Duration::from_millis(takes)).await;
                    Ok(())
                };
                let r = while_opening(opening, &mut rx, how, || silent).await;
                drop(tx);
                r
            })
        };
        let of = |ms| {
            let (cmd, rx) = ensure(ms);
            let Cmd::Ensure(until, tx) = cmd else {
                unreachable!()
            };
            (Open::For(until, tx), rx)
        };
        let (how, rx) = of(5000);
        assert!(run(20, how, Vec::new(), true).unwrap().is_ok());
        assert!(rx.recv().unwrap().is_ok());
        // Too slow: given up, which also closes a dialog, and it can be tried
        // again.
        let started = Instant::now();
        let (how, rx) = of(100);
        let end = run(60_000, how, Vec::new(), true).unwrap_err();
        assert!(matches!(end, Some(Access::Failed(_))), "{end:?}");
        let (how, late) = of(20);
        assert!(run(200, how, Vec::new(), true).unwrap().is_ok(), "goes on");
        assert!(late.recv().unwrap().is_err(), "without this paste");
        assert!(rx.recv().unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        // While the user is asked: the paste gives up, the dialog stays.
        let (cmd, rx) = ensure(5);
        assert!(run(300, Open::Asking, vec![cmd], true).unwrap().is_ok());
        assert!(rx.recv().unwrap().is_err());
        let (cmd, rx) = ensure(60_000);
        assert!(run(20, Open::Asking, vec![cmd], false).unwrap().is_ok());
        assert!(rx.recv().unwrap().is_err(), "a question: not waited for");
        // The end: a question goes away at once, a silent opening may finish,
        // because the new token comes with its end.
        let done = std::cell::Cell::new(false);
        for (silent, finishes) in [(false, false), (true, true)] {
            done.set(false);
            let (tx, mut rx) = tmpsc::unbounded_channel();
            tx.send(Cmd::Quit).ok().unwrap();
            let opening = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                done.set(true);
                Ok(())
            };
            let end = while_opening(opening, &mut rx, Open::Asking, || silent);
            assert_eq!(on_runtime(end).unwrap_err(), None);
            assert_eq!(done.get(), finishes);
        }
    }
}
