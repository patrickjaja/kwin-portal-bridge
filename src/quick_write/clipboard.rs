//! The clipboard over the data-control protocols: `ext-data-control-v1`, else
//! `zwlr-data-control-v1`. Both work without keyboard focus, which is why
//! Quick write cannot use the app's own clipboard on Wayland.
//!
//! One thread owns a Wayland connection of its own for the life of the
//! process: it serves the selection while this process owns it. Every request
//! is answered within a bound, whatever other clients do.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_seat;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client as ext;
use wayland_protocols_wlr::data_control::v1::client as wlr;

use super::conn::{Conn, Globals};
use super::proto::ClipItem;

/// Reading every format of one selection, all together.
const READ_BUDGET: Duration = Duration::from_millis(1200);
/// A single text or marker lookup.
const TEXT_BUDGET: Duration = Duration::from_millis(1000);
/// How long a caller waits for the clipboard thread.
const ANSWER: Duration = Duration::from_millis(1700);
/// Handing one format to an application that asked for it.
const SEND_BUDGET: Duration = Duration::from_secs(10);
/// Largest format read into memory.
const MAX_BYTES: usize = 32 << 20;
/// Formats saved besides the plain text and one image.
const MAX_EXTRA: usize = 8;

/// Plain text spellings, best first.
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/bmp"];
/// Password managers and clipboard histories agree on this one.
const CONCEAL_MARKER: &str = "x-kde-passwordManagerHint";

/// Notes from Klipper and Spectacle to Klipper about one offer, not content.
/// KWin refuses a source with the first while anything is on the clipboard, and
/// Klipper sets it on what it keeps for an application that was closed. They
/// are neither saved nor offered, and nobody misses them.
const KLIPPER_NOTES: [&str; 3] = [
    "application/x-kde-onlyReplaceEmpty",
    "application/x-kde-syncselection",
    "x-kde-force-image-copy",
];

type Data = Arc<HashMap<String, Vec<u8>>>;
/// One selection. `incomplete`: something on it was not or could not be read, so writing
/// `items` back would lose it.
#[derive(Debug)]
pub struct Contents {
    pub items: Vec<ClipItem>,
    pub incomplete: bool,
}

type Answer<T> = Sender<Result<T>>;

/// Does the compositor have a protocol this module can use?
pub fn available(g: &Globals) -> bool {
    g.seat.is_some() && (g.ext_data_control.is_some() || g.wlr_data_control.is_some())
}

// -------------------------------------------------------------- pure parts

fn is_plain_text(mime: &str) -> bool {
    mime.starts_with("text/plain") || TEXT_MIMES.contains(&mime)
}

/// Which offered formats a full read saves: the best plain text, other text
/// formats and file lists, and one image.
fn formats_to_read(offered: &[String]) -> Vec<String> {
    // GTK lists some formats twice.
    let mut seen = std::collections::HashSet::new();
    let offered: Vec<String> = offered
        .iter()
        .filter(|m| seen.insert(*m) && !KLIPPER_NOTES.contains(&m.as_str()))
        .cloned()
        .collect();
    let has = |m: &str| offered.iter().any(|o| o == m);
    let mut out: Vec<String> = Vec::new();
    out.extend(best_text(&offered));
    // First, so that no limit drops it: a password that is put back must keep
    // its mark, or Klipper would write it into its history. A copy without the
    // mark gets none.
    out.extend(has(CONCEAL_MARKER).then(|| CONCEAL_MARKER.to_owned()));
    out.extend(
        offered
            .iter()
            .filter(|m| {
                !is_plain_text(m)
                    && !is_picture(m)
                    && (m.starts_with("text/")
                        || m.starts_with("x-special/")
                        // "Cut" files stay cut.
                        || m.starts_with("application/x-kde-"))
            })
            .take(MAX_EXTRA)
            .cloned(),
    );
    out.extend(IMAGE_MIMES.iter().find(|m| has(m)).map(|m| (*m).to_owned()));
    out
}

/// An encoding of a picture. GTK also offers icons under two odd names, and
/// `application/x-qt-image` is Qt's own name for "a picture".
fn is_picture(m: &str) -> bool {
    (m.starts_with("image/") && m != "image/svg+xml")
        || matches!(m, "text/ico" | "application/ico" | "application/x-qt-image")
}

/// Formats that carry no content.
fn is_bookkeeping(m: &str) -> bool {
    const X11: [&str; 5] = ["TARGETS", "MULTIPLE", "TIMESTAMP", "SAVE_TARGETS", "DELETE"];
    X11.contains(&m) || KLIPPER_NOTES.contains(&m)
}

/// Does saving only `saved` lose something? Not other names of the same text,
/// other encodings of the same picture, or X11's own bookkeeping.
fn loses(offered: &[String], saved: &[String]) -> bool {
    // The same text again, for very old programs and for GTK itself.
    const TEXT: [&str; 3] = [
        "COMPOUND_TEXT",
        "GTK_TEXT_BUFFER_CONTENTS",
        "application/x-gtk-text-buffer-rich-text",
    ];
    let picture = saved.iter().any(|m| is_picture(m));
    let text = saved.iter().any(|m| is_plain_text(m));
    offered.iter().any(|m| {
        let safe = saved.contains(m)
            || is_plain_text(m)
            || is_bookkeeping(m)
            || (text && TEXT.contains(&m.as_str()))
            || (picture && is_picture(m));
        !safe
    })
}

fn best_text(offered: &[String]) -> Option<String> {
    TEXT_MIMES
        .iter()
        .find(|m| offered.iter().any(|o| o == *m))
        .map(|m| (*m).to_owned())
}

/// One format as a protocol item. Text that is not UTF-8 travels as base64.
fn to_item(mime: &str, bytes: Vec<u8>) -> ClipItem {
    if is_plain_text(mime) {
        return ClipItem {
            mime: "text/plain".into(),
            text: Some(String::from_utf8_lossy(&bytes).into_owned()),
            base64: None,
        };
    }
    let textual = mime.starts_with("text/") || mime.starts_with("x-special/");
    match String::from_utf8(bytes) {
        Ok(text) if textual => ClipItem {
            mime: mime.into(),
            text: Some(text),
            base64: None,
        },
        Ok(text) => ClipItem {
            mime: mime.into(),
            text: None,
            base64: Some(BASE64.encode(text)),
        },
        Err(e) => ClipItem {
            mime: mime.into(),
            text: None,
            base64: Some(BASE64.encode(e.as_bytes())),
        },
    }
}

/// Fetch the formats; `false`: not all of them came.
fn collect(
    formats: &[String],
    mut fetch: impl FnMut(&str) -> Result<Vec<u8>>,
) -> (Vec<ClipItem>, bool) {
    let (mut items, mut all) = (Vec::new(), true);
    for f in formats {
        let bytes = fetch(f).unwrap_or_else(|e| {
            all = false;
            super::log(format!("clipboard: {e:#}"));
            Vec::new()
        });
        if !bytes.is_empty() {
            items.push(to_item(f, bytes));
        } else if f == CONCEAL_MARKER {
            // It is there and could not be read: taken for a secret. Else a
            // password that is put back would end in Klipper's history.
            items.push(to_item(f, b"secret".to_vec()));
        }
    }
    // The mark alone is nothing to put back.
    if items.iter().all(|i| i.mime == CONCEAL_MARKER) {
        items.clear();
    }
    (items, all)
}

/// The formats to offer for `items` and `markers`. Plain text is offered
/// under every name clients ask for.
fn to_data(items: &[ClipItem], markers: &[String]) -> Result<HashMap<String, Vec<u8>>> {
    let mut data = HashMap::new();
    for i in items {
        if KLIPPER_NOTES.contains(&i.mime.as_str()) {
            continue;
        }
        let bytes = match (&i.text, &i.base64) {
            (Some(t), _) => t.clone().into_bytes(),
            (None, Some(b)) => BASE64
                .decode(b)
                .map_err(|_| anyhow!("{}: not base64", i.mime))?,
            (None, None) => bail!("{}: neither text nor base64", i.mime),
        };
        if is_plain_text(&i.mime) {
            for m in TEXT_MIMES {
                data.insert(m.to_owned(), bytes.clone());
            }
        } else {
            data.insert(i.mime.clone(), bytes);
        }
    }
    for m in markers {
        let value: &[u8] = if m == CONCEAL_MARKER { b"secret" } else { b"1" };
        data.insert(m.clone(), value.to_vec());
    }
    if data.is_empty() {
        bail!("nothing to write");
    }
    Ok(data)
}

// --------------------------------------------------------------- protocols

enum Manager {
    Ext(ext::ext_data_control_manager_v1::ExtDataControlManagerV1),
    Wlr(wlr::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1),
}

enum Device {
    Ext(ext::ext_data_control_device_v1::ExtDataControlDeviceV1),
    Wlr(wlr::zwlr_data_control_device_v1::ZwlrDataControlDeviceV1),
}

#[derive(Clone)]
enum Offer {
    Ext(ext::ext_data_control_offer_v1::ExtDataControlOfferV1),
    Wlr(wlr::zwlr_data_control_offer_v1::ZwlrDataControlOfferV1),
}

enum Source {
    Ext(ext::ext_data_control_source_v1::ExtDataControlSourceV1),
    Wlr(wlr::zwlr_data_control_source_v1::ZwlrDataControlSourceV1),
}

impl Offer {
    fn receive(&self, mime: String, fd: &OwnedFd) {
        match self {
            Offer::Ext(o) => o.receive(mime, fd.as_fd()),
            Offer::Wlr(o) => o.receive(mime, fd.as_fd()),
        }
    }

    fn destroy(&self) {
        match self {
            Offer::Ext(o) => o.destroy(),
            Offer::Wlr(o) => o.destroy(),
        }
    }
}

impl Source {
    fn id(&self) -> ObjectId {
        match self {
            Source::Ext(s) => s.id(),
            Source::Wlr(s) => s.id(),
        }
    }

    fn offer(&self, mime: String) {
        match self {
            Source::Ext(s) => s.offer(mime),
            Source::Wlr(s) => s.offer(mime),
        }
    }

    fn destroy(&self) {
        match self {
            Source::Ext(s) => s.destroy(),
            Source::Wlr(s) => s.destroy(),
        }
    }
}

impl Device {
    fn set_selection(&self, source: Option<&Source>) {
        match (self, source) {
            (Device::Ext(d), Some(Source::Ext(s))) => d.set_selection(Some(s)),
            (Device::Wlr(d), Some(Source::Wlr(s))) => d.set_selection(Some(s)),
            (Device::Ext(d), _) => d.set_selection(None),
            (Device::Wlr(d), _) => d.set_selection(None),
        }
    }
}

#[derive(Default)]
struct State {
    /// Offers announced so far, with their formats.
    offers: HashMap<ObjectId, (Offer, Vec<String>)>,
    selection: Option<ObjectId>,
    /// The selection this process owns.
    own: Option<(Source, Data)>,
    /// The seat went away with our device.
    finished: bool,
}

impl State {
    fn drop_offer(&mut self, id: &ObjectId) {
        if let Some((o, _)) = self.offers.remove(id) {
            o.destroy();
        }
    }

    fn select(&mut self, new: Option<ObjectId>) {
        if let Some(old) = std::mem::replace(&mut self.selection, new)
            && self.selection.as_ref() != Some(&old)
        {
            self.drop_offer(&old);
        }
    }

    fn cancelled(&mut self, id: &ObjectId) {
        if self.own.as_ref().is_some_and(|(s, _)| s.id() == *id)
            && let Some((s, _)) = self.own.take()
        {
            s.destroy();
        }
    }

    /// Another client wants our data. Written on its own thread: a reader
    /// that stalls must not stall the clipboard.
    fn send(&self, id: &ObjectId, mime: String, fd: OwnedFd) {
        let Some((_, data)) = self.own.as_ref().filter(|(s, _)| s.id() == *id) else {
            return;
        };
        let data = data.clone();
        let _ = std::thread::Builder::new()
            .name("clipboard-send".into())
            .spawn(move || {
                if let Some(bytes) = data.get(&mime)
                    && let Err(e) = write_all(fd, bytes, SEND_BUDGET)
                {
                    super::log(format!("clipboard: {mime} was not taken: {e}"));
                }
            });
    }
}

/// The two protocols are the same apart from their names.
macro_rules! data_control {
    ($variant:ident, $root:ident,
     $mgr_mod:ident :: $Mgr:ident, $dev_mod:ident :: $Dev:ident,
     $offer_mod:ident :: $Offer:ident, $src_mod:ident :: $Src:ident) => {
        wayland_client::delegate_noop!(State: ignore $root::$mgr_mod::$Mgr);

        impl Dispatch<$root::$dev_mod::$Dev, ()> for State {
            fn event(
                state: &mut Self,
                _dev: &$root::$dev_mod::$Dev,
                event: $root::$dev_mod::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                use $root::$dev_mod::Event;
                match event {
                    Event::DataOffer { id } => {
                        state
                            .offers
                            .insert(id.id(), (Offer::$variant(id), Vec::new()));
                    }
                    Event::Selection { id } => state.select(id.map(|o| o.id())),
                    Event::PrimarySelection { id: Some(o) } => state.drop_offer(&o.id()),
                    Event::Finished => state.finished = true,
                    _ => {}
                }
            }

            wayland_client::event_created_child!(State, $root::$dev_mod::$Dev, [
                $root::$dev_mod::EVT_DATA_OFFER_OPCODE => ($root::$offer_mod::$Offer, ()),
            ]);
        }

        impl Dispatch<$root::$offer_mod::$Offer, ()> for State {
            fn event(
                state: &mut Self,
                offer: &$root::$offer_mod::$Offer,
                event: $root::$offer_mod::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                if let $root::$offer_mod::Event::Offer { mime_type } = event
                    && let Some((_, mimes)) = state.offers.get_mut(&offer.id())
                {
                    mimes.push(mime_type);
                }
            }
        }

        impl Dispatch<$root::$src_mod::$Src, ()> for State {
            fn event(
                state: &mut Self,
                source: &$root::$src_mod::$Src,
                event: $root::$src_mod::Event,
                _data: &(),
                _conn: &Connection,
                _qh: &QueueHandle<Self>,
            ) {
                match event {
                    $root::$src_mod::Event::Send { mime_type, fd } => {
                        state.send(&source.id(), mime_type, fd)
                    }
                    $root::$src_mod::Event::Cancelled => state.cancelled(&source.id()),
                    _ => {}
                }
            }
        }
    };
}

data_control!(
    Ext,
    ext,
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1
);
data_control!(
    Wlr,
    wlr,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1
);
wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);

// ------------------------------------------------------------------ thread

enum Cmd {
    Read(Answer<Contents>),
    ReadText(Answer<String>),
    Has(String, Answer<bool>),
    Write(HashMap<String, Vec<u8>>, Answer<()>),
    Clear(Answer<()>),
}

/// Handle of the clipboard thread. Dropping it ends the thread and with it
/// the ownership of the selection.
pub struct Clipboard {
    cmds: Sender<Cmd>,
    /// Closed or written to: the thread looks at `cmds`.
    wake: OwnedFd,
}

fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: room for the two descriptors pipe2 returns.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("pipe");
    }
    // SAFETY: two fresh descriptors nobody else owns.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Write everything within `budget`. The pipe may be non-blocking (Xwayland's
/// is) and holds 64 KiB, so a full one is waited for; so is a reader that
/// never reads, but not for ever.
fn write_all(fd: OwnedFd, mut bytes: &[u8], budget: Duration) -> std::io::Result<()> {
    let until = Instant::now() + budget;
    // SAFETY: flag changes on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let mut file = File::from(fd);
    while !bytes.is_empty() {
        match file.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                wait_for([file.as_raw_fd()], libc::POLLOUT, Some(left));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Wait until one of `fds` is readable (or closed). Which ones are.
fn poll<const N: usize>(fds: [i32; N], timeout: Option<Duration>) -> [bool; N] {
    wait_for(fds, libc::POLLIN, timeout)
}

fn wait_for<const N: usize>(
    fds: [i32; N],
    events: libc::c_short,
    timeout: Option<Duration>,
) -> [bool; N] {
    let mut p = fds.map(|fd| libc::pollfd {
        fd,
        events,
        revents: 0,
    });
    let ms = timeout.map_or(-1, |t| {
        i32::try_from(t.as_millis()).unwrap_or(i32::MAX).max(1)
    });
    // SAFETY: a valid array of N pollfd.
    let n = unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, ms) };
    if n <= 0 {
        return [false; N];
    }
    p.map(|p| p.revents != 0)
}

struct Worker {
    conn: Conn,
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    device: Device,
}

impl Clipboard {
    pub fn start() -> Result<Self> {
        let conn = Conn::connect()?;
        let mut queue = conn.conn.new_event_queue::<State>();
        let qh = queue.handle();
        let seat = conn.bind_seat(&qh)?;
        let (manager, device) = if let Some(g) = conn.globals.ext_data_control {
            let m: ext::ext_data_control_manager_v1::ExtDataControlManagerV1 =
                conn.bind(g, 1, &qh, ());
            let d = m.get_data_device(&seat, &qh, ());
            (Manager::Ext(m), Device::Ext(d))
        } else if let Some(g) = conn.globals.wlr_data_control {
            let m: wlr::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 =
                conn.bind(g, 2, &qh, ());
            let d = m.get_data_device(&seat, &qh, ());
            (Manager::Wlr(m), Device::Wlr(d))
        } else {
            bail!("the compositor has no data-control protocol");
        };
        let mut state = State::default();
        queue.roundtrip(&mut state).context("clipboard roundtrip")?;
        let mut worker = Worker {
            conn,
            queue,
            state,
            manager,
            device,
        };
        let (cmds, rx) = mpsc::channel();
        let (wake_rd, wake) = pipe()?;
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                if let Err(e) = worker.run(&rx, &wake_rd) {
                    super::log(format!("clipboard: {e:#}"));
                }
            })?;
        Ok(Self { cmds, wake })
    }

    fn ask<T>(&self, make: impl FnOnce(Answer<T>) -> Cmd) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.cmds
            .send(make(tx))
            .map_err(|_| anyhow!("the clipboard connection is gone"))?;
        // SAFETY: one byte from a valid buffer to our own pipe.
        unsafe { libc::write(self.wake.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        match rx.recv_timeout(ANSWER) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("the clipboard did not answer in time"),
            Err(_) => bail!("the clipboard connection is gone"),
        }
    }

    pub fn read(&self) -> Result<Contents> {
        self.ask(Cmd::Read)
    }

    pub fn read_text(&self) -> Result<String> {
        self.ask(Cmd::ReadText)
    }

    pub fn has(&self, format: &str) -> Result<bool> {
        self.ask(|a| Cmd::Has(format.to_owned(), a))
    }

    /// Returns once the compositor made our data the selection.
    pub fn write(&self, items: &[ClipItem], markers: &[String]) -> Result<()> {
        let data = to_data(items, markers)?;
        self.ask(|a| Cmd::Write(data, a))
    }

    pub fn clear(&self) -> Result<()> {
        self.ask(Cmd::Clear)
    }
}

impl Worker {
    fn run(&mut self, cmds: &Receiver<Cmd>, wake: &OwnedFd) -> Result<()> {
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            self.queue.flush()?;
            // `None`: events are already queued, dispatch them first.
            let Some(guard) = self.queue.prepare_read() else {
                continue;
            };
            let fd = guard.connection_fd().as_raw_fd();
            let [wayland, woken] = poll([fd, wake.as_raw_fd()], None);
            if wayland {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(e))
                        if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
            } else {
                drop(guard);
            }
            if woken {
                let mut buf = [0u8; 64];
                // SAFETY: reading into a local buffer of that length.
                let n = unsafe { libc::read(wake.as_raw_fd(), buf.as_mut_ptr().cast(), 64) };
                if n == 0 {
                    return Ok(()); // The handle was dropped.
                }
                while let Ok(cmd) = cmds.try_recv() {
                    self.answer(cmd);
                }
            }
        }
    }

    /// See everything the compositor sent so far (a lost selection included).
    fn sync(&mut self) -> Result<()> {
        self.queue
            .roundtrip(&mut self.state)
            .context("clipboard roundtrip")?;
        if self.state.finished {
            bail!("the seat's clipboard is gone");
        }
        Ok(())
    }

    fn answer(&mut self, cmd: Cmd) {
        // A caller that gave up waiting is no problem: the send just fails.
        match cmd {
            Cmd::Read(a) => drop(a.send(self.read())),
            Cmd::ReadText(a) => drop(a.send(self.read_text())),
            Cmd::Has(f, a) => {
                let r = self.sync().map(|()| self.offered().contains(&f));
                drop(a.send(r));
            }
            Cmd::Write(d, a) => drop(a.send(self.write(d))),
            Cmd::Clear(a) => drop(a.send(self.clear())),
        }
    }

    fn offered(&self) -> Vec<String> {
        if let Some((_, data)) = &self.state.own {
            return data.keys().cloned().collect();
        }
        self.state
            .selection
            .as_ref()
            .and_then(|id| self.state.offers.get(id))
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    /// One format of the current selection. Our own is answered from memory:
    /// asking the compositor would wait for ourselves.
    fn fetch(&mut self, mime: &str, until: Instant) -> Result<Vec<u8>> {
        if let Some((_, data)) = &self.state.own {
            return data
                .get(mime)
                .cloned()
                .ok_or_else(|| anyhow!("{mime}: not offered"));
        }
        let offer = self
            .state
            .selection
            .as_ref()
            .and_then(|id| self.state.offers.get(id))
            .map(|(o, _)| o.clone())
            .ok_or_else(|| anyhow!("the clipboard is empty"))?;
        let (rd, wr) = pipe()?;
        offer.receive(mime.to_owned(), &wr);
        self.queue.flush()?;
        drop(wr);
        let mut file = File::from(rd);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || !poll([file.as_raw_fd()], Some(left))[0] {
                bail!("{mime}: the owner of the clipboard did not answer in time");
            }
            let n = file.read(&mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
            if out.len() > MAX_BYTES {
                bail!("{mime}: too large");
            }
        }
    }

    fn read(&mut self) -> Result<Contents> {
        self.sync()?;
        let until = Instant::now() + READ_BUDGET;
        let offered = self.offered();
        let formats = formats_to_read(&offered);
        let (items, all) = collect(&formats, |f| self.fetch(f, until));
        let mut incomplete = !all || loses(&offered, &formats);
        // Something was there, and none of it came along. (Klipper can offer a
        // note and nothing else.)
        incomplete |= items.is_empty() && !offered.iter().all(|m| is_bookkeeping(m));
        Ok(Contents { items, incomplete })
    }

    fn read_text(&mut self) -> Result<String> {
        self.sync()?;
        match best_text(&self.offered()) {
            None => Ok(String::new()),
            Some(m) => {
                let bytes = self.fetch(&m, Instant::now() + TEXT_BUDGET)?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
        }
    }

    fn write(&mut self, data: HashMap<String, Vec<u8>>) -> Result<()> {
        self.sync()?;
        let qh = self.queue.handle();
        let source = match &self.manager {
            Manager::Ext(m) => Source::Ext(m.create_data_source(&qh, ())),
            Manager::Wlr(m) => Source::Wlr(m.create_data_source(&qh, ())),
        };
        // Plain text first: some clients take the first format they know.
        let mut mimes: Vec<&String> = data.keys().collect();
        mimes.sort_by_key(|m| {
            let rank = TEXT_MIMES.iter().position(|t| t == m);
            (rank.unwrap_or(TEXT_MIMES.len()), (*m).clone())
        });
        for m in mimes {
            source.offer(m.clone());
        }
        let id = source.id();
        self.device.set_selection(Some(&source));
        if let Some((old, _)) = self.state.own.replace((source, Arc::new(data))) {
            old.destroy();
        }
        self.sync()?;
        if self.state.own.as_ref().is_none_or(|(s, _)| s.id() != id) {
            bail!("another application took the clipboard");
        }
        Ok(())
    }

    fn clear(&mut self) -> Result<()> {
        self.device.set_selection(None);
        if let Some((old, _)) = self.state.own.take() {
            old.destroy();
        }
        self.sync()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Destroying the source gives the selection up if it is still ours.
        // `set_selection(None)` would also clear what someone copied since.
        if let Some((s, _)) = self.state.own.take() {
            s.destroy();
        }
        let _ = self.conn.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn formats_worth_saving() {
        // A browser selection.
        let offered = strs(&[
            "TARGETS",
            "text/html",
            "UTF8_STRING",
            "text/plain",
            "text/plain;charset=utf-8",
            "chromium/x-source-url",
        ]);
        assert_eq!(
            formats_to_read(&offered),
            ["text/plain;charset=utf-8", "text/html"]
        );
        // An image editor: one image, PNG preferred.
        let offered = strs(&["image/bmp", "image/png", "image/x-icon"]);
        assert_eq!(formats_to_read(&offered), ["image/png"]);
        // Copied files keep their file-manager format.
        let offered = strs(&["x-special/gnome-copied-files", "text/uri-list", "STRING"]);
        assert_eq!(
            formats_to_read(&offered),
            ["STRING", "x-special/gnome-copied-files", "text/uri-list"]
        );
        let offered = strs(&[
            "application/x-kde-cutselection",
            "text/uri-list",
            "x-kde-passwordManagerHint",
        ]);
        let saved = formats_to_read(&offered);
        assert_eq!(
            saved,
            [
                "x-kde-passwordManagerHint",
                "application/x-kde-cutselection",
                "text/uri-list"
            ]
        );
        assert!(!loses(&offered, &saved));
        let hint = to_item("x-kde-passwordManagerHint", b"secret".to_vec());
        let back = to_data(&[hint], &[]).unwrap();
        assert_eq!(back["x-kde-passwordManagerHint"], b"secret");
        assert!(formats_to_read(&[]).is_empty());
        let lost = |o: &[&str]| loses(&strs(o), &formats_to_read(&strs(o)));
        assert!(!lost(&["UTF8_STRING", "TEXT", "TARGETS", "text/html"]));
        assert!(!lost(&["image/png", "image/bmp", "TIMESTAMP"]));
        assert!(lost(&["text/plain", "application/x-openoffice"]));
        assert!(lost(&["image/tiff"]));
        assert!(lost(&["image/png", "image/svg+xml"]));
        let many: Vec<String> = (0..9).map(|i| format!("text/x-{i}")).collect();
        assert!(loses(&many, &formats_to_read(&many)));
    }

    #[test]
    fn other_names_of_a_picture_or_a_text_lose_nothing() {
        let saved = |o: &[&str]| formats_to_read(&strs(o));
        let lost = |o: &[&str]| loses(&strs(o), &saved(o));
        // GTK, twice as it does; then Qt.
        let gtk = [
            "image/png",
            "image/bmp",
            "text/ico",
            "application/ico",
            "image/x-icon",
            "image/png",
        ];
        assert_eq!(saved(&gtk), ["image/png"], "one picture, no text");
        assert!(!lost(&gtk));
        let qt = ["application/x-qt-image", "image/png", "image/x-xbitmap"];
        assert_eq!(saved(&qt), ["image/png"]);
        assert!(!lost(&qt));
        assert_eq!(saved(&["text/html", "text/html"]), ["text/html"]);
        assert!(!lost(&[
            "UTF8_STRING",
            "COMPOUND_TEXT",
            "GTK_TEXT_BUFFER_CONTENTS",
            "application/x-gtk-text-buffer-rich-text"
        ]));
        // Alone they are all there is, and it was not saved.
        for alone in ["application/x-qt-image", "text/ico", "COMPOUND_TEXT"] {
            assert!(lost(&[alone]), "{alone}");
        }
        assert!(lost(&["image/png", "application/x-qt-other"]));
    }

    /// The application the user copied from was closed: Klipper offers the text
    /// from then on, with a mark that KWin takes only onto an empty clipboard.
    #[test]
    fn what_klipper_keeps_for_a_closed_application_can_be_put_back() {
        let klipper = strs(&[
            "text/plain;charset=utf-8",
            "text/html",
            "application/x-kde-onlyReplaceEmpty",
            "application/x-kde-syncselection",
        ]);
        let saved = formats_to_read(&klipper);
        assert_eq!(saved, ["text/plain;charset=utf-8", "text/html"]);
        assert!(!loses(&klipper, &saved));
        let nothing = strs(&["application/x-kde-onlyReplaceEmpty"]);
        assert!(formats_to_read(&nothing).is_empty() && !loses(&nothing, &[]));
        assert!(nothing.iter().all(|m| is_bookkeeping(m)));
        let spectacle = strs(&["image/png", "x-kde-force-image-copy"]);
        assert!(!loses(&spectacle, &formats_to_read(&spectacle)));
        // Also when somebody asks for it.
        let mark = to_item("application/x-kde-onlyReplaceEmpty", b"1".to_vec());
        let text = to_item("text/html", b"<b>x</b>".to_vec());
        let data = to_data(&[mark.clone(), text], &[]).unwrap();
        assert_eq!(data.keys().collect::<Vec<_>>(), ["text/html"]);
        assert!(to_data(&[mark], &[]).is_err());
    }

    #[test]
    fn a_mark_that_cannot_be_read_counts_as_a_secret() {
        let formats = strs(&["text/plain", CONCEAL_MARKER]);
        for unreadable in [true, false] {
            let (items, all) = collect(&formats, |f| match f {
                "text/plain" => Ok(b"password".to_vec()),
                _ if unreadable => bail!("the owner did not answer in time"),
                _ => Ok(Vec::new()),
            });
            assert_eq!(all, !unreadable);
            let data = to_data(&items, &[]).unwrap();
            assert_eq!(data[CONCEAL_MARKER], b"secret");
            assert_eq!(data["text/plain"], b"password");
        }
        // The other way round there is nothing to put back.
        let (items, all) = collect(&formats, |f| match f {
            CONCEAL_MARKER => Ok(b"secret".to_vec()),
            _ => bail!("no answer"),
        });
        assert!(items.is_empty() && !all);
    }

    /// The mark comes back exactly when the user's own copy had it.
    #[test]
    fn a_restored_copy_is_marked_as_it_was() {
        let restored = |offered: &[&str]| {
            let saved = formats_to_read(&strs(offered));
            let items: Vec<ClipItem> = saved.iter().map(|m| to_item(m, b"x".to_vec())).collect();
            to_data(&items, &[]).unwrap().contains_key(CONCEAL_MARKER)
        };
        assert!(restored(&["text/plain", CONCEAL_MARKER]));
        assert!(!restored(&["text/plain", "text/html"]));
    }

    #[test]
    fn items_round_trip() {
        let png = vec![0x89, b'P', b'N', b'G', 0, 255];
        let items = vec![
            to_item("UTF8_STRING", "gr\u{fc}n".into()),
            to_item("text/html", b"<b>x</b>".to_vec()),
            to_item("image/png", png.clone()),
        ];
        assert_eq!(items[0].mime, "text/plain");
        assert_eq!(items[0].text.as_deref(), Some("gr\u{fc}n"));
        assert_eq!(items[1].text.as_deref(), Some("<b>x</b>"));
        assert!(items[2].text.is_none());
        let data = to_data(&items, &[]).unwrap();
        for m in TEXT_MIMES {
            assert_eq!(data[m], "gr\u{fc}n".as_bytes(), "{m}");
        }
        assert_eq!(data["image/png"], png);
        assert_eq!(data["text/html"], b"<b>x</b>");
    }

    #[test]
    fn large_data_through_a_non_blocking_pipe() {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
        let (rd, wr) = pipe().unwrap();
        let want = data.clone();
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut f = File::from(rd);
            let mut buf = [0u8; 4096];
            // Slower than the writer, so the pipe fills up.
            std::thread::sleep(Duration::from_millis(50));
            while let Ok(n @ 1..) = f.read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
            out == want
        });
        write_all(wr, &data, Duration::from_secs(5)).unwrap();
        assert!(reader.join().unwrap());

        // A client that never reads does not keep us for ever.
        let (_rd, wr) = pipe().unwrap();
        let t = Instant::now();
        let e = write_all(wr, &data, Duration::from_millis(150)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn markers_and_bad_items() {
        let text = ClipItem {
            mime: "text/plain".into(),
            text: Some("a".into()),
            base64: None,
        };
        let markers = strs(&["ClaudePastedText", "x-kde-passwordManagerHint"]);
        let d = to_data(std::slice::from_ref(&text), &markers).unwrap();
        assert_eq!(d["x-kde-passwordManagerHint"], b"secret");
        assert!(d.contains_key("ClaudePastedText"));
        assert_eq!(d.len(), 7);
        assert!(to_data(&[], &[]).is_err());
        let empty = ClipItem {
            text: None,
            ..text.clone()
        };
        assert!(to_data(&[empty], &[]).is_err());
        let bad = ClipItem {
            mime: "image/png".into(),
            text: None,
            base64: Some("***".into()),
        };
        assert!(to_data(&[bad], &[]).is_err());
    }
}
