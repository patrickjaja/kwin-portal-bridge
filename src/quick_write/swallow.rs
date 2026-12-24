//! Taking Escape, Return, Tab and the page keys away from applications while a
//! card is up: session shortcuts in kglobalaccel, like `abort-watch` does for
//! Escape (see its module for the D-Bus API and the `_k_session:` prefix).
//!
//! One component per app id, so that profiles do not disturb each other and a
//! start can remove what a killed predecessor left.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use dbus::blocking::Connection;

use super::proto::SwallowKey;
use crate::abort_watch::{
    COMPONENT_IFACE, KGA_IFACE, KGA_NAME, KGA_PATH, KeySeq, MATCH_EQUAL, MATCH_SHADOWS,
    NO_AUTOLOADING, NO_SUCH_COMPONENT, SET_PRESENT, ShortcutInfo, Users, call, came_back,
    component_is_active,
};

const FRIENDLY: &str = "Claude: Quick write";
const PREFIX: &str = "_k_session:quick-write-";

const ALL: [SwallowKey; 6] = [
    SwallowKey::Escape,
    SwallowKey::Return,
    SwallowKey::CtrlReturn,
    SwallowKey::Tab,
    SwallowKey::PageUp,
    SwallowKey::PageDown,
];

/// `Qt::Key`, with `Qt::ControlModifier` for Ctrl+Return.
fn qt_key(k: SwallowKey) -> i32 {
    match k {
        SwallowKey::Escape => 0x0100_0000,
        SwallowKey::Tab => 0x0100_0001,
        SwallowKey::Return => 0x0100_0004,
        SwallowKey::CtrlReturn => CTRL | 0x0100_0004,
        SwallowKey::PageUp => 0x0100_0016,
        SwallowKey::PageDown => 0x0100_0017,
    }
}

fn label(k: SwallowKey) -> &'static str {
    match k {
        SwallowKey::Escape => "Escape",
        SwallowKey::Return => "Return",
        SwallowKey::CtrlReturn => "Ctrl+Return",
        SwallowKey::Tab => "Tab",
        SwallowKey::PageUp => "Page Up",
        SwallowKey::PageDown => "Page Down",
    }
}

fn action(k: SwallowKey) -> String {
    format!("{PREFIX}{}", k.vk())
}

/// The key an action name of ours stands for.
pub fn key_of(action: &str) -> Option<SwallowKey> {
    let vk = action.strip_prefix(PREFIX)?;
    ALL.into_iter().find(|k| k.vk() == vk)
}

/// The names of all actions that can be registered.
pub fn actions() -> Vec<String> {
    ALL.into_iter().map(action).collect()
}

pub fn component(app_id: &str) -> String {
    format!("claude-quick-write-{app_id}")
}

const CTRL: i32 = 0x0400_0000;
const SHIFT: i32 = 0x0200_0000;
const ALT: i32 = 0x0800_0000;

/// The key together with the hold keys that can still be down: Escape cancels
/// a running dictation, and Ctrl+Escape would do something else in the app.
fn with_hold_keys(k: SwallowKey) -> Vec<i32> {
    match k {
        SwallowKey::Escape => [CTRL, SHIFT, CTRL | SHIFT, ALT]
            .map(|m| m | qt_key(k))
            .to_vec(),
        _ => Vec::new(),
    }
}

fn seq(code: i32) -> KeySeq {
    (vec![code, 0, 0, 0],)
}

fn is_seq(s: &KeySeq, code: i32) -> bool {
    matches!(s.0.split_first(), Some((q, rest)) if *q == code && rest.iter().all(|x| *x == 0))
}

/// Who uses the key, as "component: action".
fn owners(infos: &[ShortcutInfo]) -> String {
    let mut out: Vec<String> = Vec::new();
    for i in infos {
        let name = |friendly: &str, unique: &str| {
            if friendly.is_empty() {
                unique
            } else {
                friendly
            }
            .to_owned()
        };
        let who = format!("{}: {}", name(&i.3, &i.2), name(&i.1, &i.0));
        if !out.contains(&who) {
            out.push(who);
        }
    }
    out.join("; ")
}

/// The app asks again every 10 s while a card is up. When it stops doing so it
/// hangs, and the keys go back to the other applications.
const LEASE: Duration = Duration::from_secs(30);
/// Pause after a failed attempt; longer when the attempt itself was slow.
const RETRY: Duration = Duration::from_secs(1);

/// What [`Swallow`] needs from the desktop.
pub trait Shortcuts {
    /// Register one key. A sentence when something else already uses it.
    fn take(&self, k: SwallowKey) -> Result<Option<String>>;
    fn release(&self, k: SwallowKey) -> Result<()>;
    /// Remove everything of ours, and check that it is gone. Idempotent.
    fn remove_all(&self) -> Result<()>;
}

/// Keeps the registered keys in line with what was asked for. A key that stays
/// registered by mistake is dead in every application, so nothing counts as
/// released before kglobalaccel said so, and failures are tried again.
pub struct Swallow<S: Shortcuts> {
    keys: S,
    /// Keys that are, or may still be, registered and are wanted.
    held: BTreeSet<SwallowKey>,
    /// Those of them that work.
    taken: BTreeSet<SwallowKey>,
    notes: Vec<String>,
    asked: BTreeSet<SwallowKey>,
    /// A new hold key is being recorded: nothing is taken until that is over.
    suspended: bool,
    /// When [`Self::set`] asked for keys last.
    renewed: Option<Instant>,
    /// Keys of ours that are pressed right now.
    down: BTreeSet<SwallowKey>,
    /// No new attempt before this.
    retry_at: Option<Instant>,
    /// The last request that was carried out completely. `None` at the start:
    /// a killed predecessor can have left something.
    done: Option<BTreeSet<SwallowKey>>,
}

impl<S: Shortcuts> Swallow<S> {
    pub fn new(keys: S) -> Self {
        Self {
            keys,
            held: BTreeSet::new(),
            taken: BTreeSet::new(),
            notes: Vec::new(),
            asked: BTreeSet::new(),
            suspended: false,
            renewed: None,
            down: BTreeSet::new(),
            retry_at: None,
            done: None,
        }
    }

    /// kglobalaccel was restarted: nothing of ours is registered any more.
    pub fn forget(&mut self) {
        self.held.clear();
        self.taken.clear();
        self.done = None;
    }

    fn holds(&self, k: SwallowKey) -> bool {
        self.held.contains(&k)
    }

    /// A key went down or up. `false`: it is not one of the keys in use, and
    /// nobody should hear of it.
    pub fn edge(&mut self, k: SwallowKey, down: bool) -> bool {
        if !self.holds(k) {
            return false;
        }
        if down {
            self.down.insert(k);
        } else {
            self.down.remove(&k);
        }
        true
    }

    /// Keys that were pressed when they were given back: their release will not
    /// be seen, so it is reported now. Each once.
    pub fn let_go(&mut self) -> Vec<SwallowKey> {
        let gone: Vec<SwallowKey> = self.down.difference(&self.held).copied().collect();
        for k in &gone {
            self.down.remove(k);
        }
        gone
    }

    /// Finish what failed. Called regularly.
    pub fn retry(&mut self) {
        if self.done.is_some() || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let started = Instant::now();
        if let Err(e) = self.apply() {
            super::log(format!("key shortcuts: {e:#}"));
            self.retry_at = Some(Instant::now() + RETRY.max(started.elapsed() * 3));
        }
    }

    /// Give the keys back when nobody asked for them for a while. `true`: that
    /// happened now.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self
            .renewed
            .is_none_or(|t| now.saturating_duration_since(t) < LEASE)
        {
            return false;
        }
        if let Err(e) = self.set(&[]) {
            super::log(format!("key shortcuts: {e:#}"));
        }
        true
    }

    /// Take exactly these keys (empty: none). Keys that something else already
    /// uses stay there: one sentence each. `Err`: not all of it was done, and
    /// [`Self::retry`] goes on.
    pub fn set(&mut self, keys: &[SwallowKey]) -> Result<Vec<String>> {
        self.asked = keys.iter().copied().collect();
        self.renewed = (!keys.is_empty()).then(Instant::now);
        self.apply()?;
        Ok(self.notes.clone())
    }

    /// Give the keys back until this is called with `false`.
    pub fn suspend(&mut self, on: bool) -> Result<()> {
        self.suspended = on;
        self.apply()
    }

    fn apply(&mut self) -> Result<()> {
        let want = if self.suspended {
            BTreeSet::new()
        } else {
            self.asked.clone()
        };
        if self.done.as_ref() == Some(&want) {
            return Ok(());
        }
        let clean = self.done.take().is_some();
        self.notes.clear();
        if want.is_empty() {
            self.held.clear();
            self.taken.clear();
            self.keys.remove_all()?;
            self.done = Some(want);
            return Ok(());
        }
        if !clean && self.held.is_empty() {
            self.keys.remove_all()?;
        }
        for k in self.held.difference(&want).copied().collect::<Vec<_>>() {
            self.taken.remove(&k);
            self.keys.release(k)?;
            self.held.remove(&k);
        }
        for k in want.difference(&self.taken).copied().collect::<Vec<_>>() {
            // Listed first: a call that fails half way may have registered it.
            self.held.insert(k);
            match self.keys.take(k)? {
                None => {
                    self.taken.insert(k);
                }
                Some(note) => {
                    self.held.remove(&k);
                    self.notes.push(note);
                }
            }
        }
        self.done = Some(want);
        Ok(())
    }
}

/// What came of [`Kga::register`].
#[derive(Debug, PartialEq)]
pub enum Taken {
    Yes,
    /// These global shortcuts use the key.
    Owned(String),
    No,
}

/// Actions of one component in kglobalaccel. One component per app id and
/// purpose.
pub struct Kga {
    conn: Connection,
    component: String,
    /// By action of ours: entries of programs that did not use the key when it
    /// was taken.
    idle: RefCell<BTreeMap<String, Vec<ShortcutInfo>>>,
    /// What was logged about them, once each.
    told: RefCell<BTreeSet<String>>,
}

impl Kga {
    pub fn new(conn: Connection, component: String) -> Self {
        Self {
            conn,
            component,
            idle: RefCell::default(),
            told: RefCell::default(),
        }
    }

    /// Is kglobalaccel there at all?
    pub fn is_available(conn: &Connection) -> bool {
        crate::abort_watch::kglobalaccel_owner(conn).is_ok()
    }

    fn id(&self, action: &str, label: &str) -> Vec<String> {
        [self.component.as_str(), action, FRIENDLY, label]
            .map(str::to_owned)
            .to_vec()
    }

    fn kga(
        &self,
        member: &str,
        args: impl FnOnce(dbus::Message) -> dbus::Message,
    ) -> Result<dbus::Message> {
        call(&self.conn, KGA_NAME, KGA_PATH, KGA_IFACE, member, args)
            .map_err(|e| anyhow!("kglobalaccel {member}: {}", e.message().unwrap_or("failed")))
    }

    fn is_active(&self, component: &str) -> Result<bool> {
        component_is_active(&self.conn, component)
            .map_err(|e| anyhow!("kglobalaccel isActive: {e}"))
    }

    /// Global shortcuts of others that use this key, or did.
    fn users_of(&self, code: i32) -> Result<Users> {
        let ask = |kind: i32| -> Result<Vec<ShortcutInfo>> {
            let reply = self.kga("globalShortcutsByKey", |m| m.append2(seq(code), (kind,)))?;
            Ok(reply.read1()?)
        };
        let (equal, sequences) = (ask(MATCH_EQUAL)?, ask(MATCH_SHADOWS)?);
        Users::sort(equal, sequences, &self.component, |c| self.is_active(c))
    }

    fn component_call(&self, member: &str) -> Result<Option<dbus::Message>> {
        let gone = |e: &dbus::Error| {
            matches!(
                e.name(),
                Some(NO_SUCH_COMPONENT | "org.freedesktop.DBus.Error.UnknownObject")
            )
        };
        let path = match call(
            &self.conn,
            KGA_NAME,
            KGA_PATH,
            KGA_IFACE,
            "getComponent",
            |m| m.append1(self.component.as_str()),
        ) {
            Ok(r) => r.read1::<dbus::Path>()?.into_static(),
            Err(e) if gone(&e) => return Ok(None),
            Err(e) => return Err(anyhow!("kglobalaccel getComponent: {e}")),
        };
        match call(&self.conn, KGA_NAME, &path, COMPONENT_IFACE, member, |m| m) {
            Ok(r) => Ok(Some(r)),
            Err(e) if gone(&e) => Ok(None),
            Err(e) => Err(anyhow!("kglobalaccel {member}: {e}")),
        }
    }

    fn names(&self) -> Result<Vec<String>> {
        Ok(match self.component_call("shortcutNames")? {
            Some(r) => r.read1()?,
            None => Vec::new(),
        })
    }
}

impl Kga {
    /// Take the key `code` for an action, and those of `more` that nobody has.
    pub fn register(&self, action: &str, label: &str, code: i32, more: &[i32]) -> Result<Taken> {
        let users = self.users_of(code)?;
        if !users.live.is_empty() {
            return Ok(Taken::Owned(owners(&users.live)));
        }
        let mut seqs = vec![seq(code)];
        for code in more {
            // One that the user already has stays the user's.
            if self.users_of(*code)?.live.is_empty() {
                seqs.push(seq(*code));
            }
        }
        let id = self.id(action, label);
        self.kga("doRegister", |m| m.append1(id.clone()))?;
        let reply = self.kga("setShortcutKeys", |m| {
            m.append3(id, seqs, SET_PRESENT | NO_AUTOLOADING)
        })?;
        let active = reply.read1::<Vec<KeySeq>>()?;
        if !active.iter().any(|s| is_seq(s, code)) {
            self.drop_action(action, label)?;
            // Before Plasma 6.7 an idle entry blocks the key as well.
            return Ok(match users.idle.as_slice() {
                [] => Taken::No,
                idle => Taken::Owned(owners(idle)),
            });
        }
        if !users.idle.is_empty() {
            let note = format!(
                "{label}: also listed for {}, which does not use the key now: taken",
                owners(&users.idle)
            );
            if self.told.borrow_mut().insert(note.clone()) {
                super::log(note);
            }
        }
        self.idle.borrow_mut().insert(action.to_owned(), users.idle);
        Ok(Taken::Yes)
    }

    /// Who came back for a key that was taken while they did not use it. KDE
    /// gives it to them, the older entry.
    pub fn overtaken(&self, action: &str) -> Result<Option<String>> {
        let idle = self.idle.borrow();
        let Some(idle) = idle.get(action) else {
            return Ok(None);
        };
        let back = came_back(idle, |c| self.is_active(c))?;
        Ok((!back.is_empty()).then(|| owners(&back)))
    }

    pub fn drop_action(&self, action: &str, label: &str) -> Result<()> {
        self.kga("setInactive", |m| m.append1(self.id(action, label)))?;
        self.kga("unregister", |m| m.append2(self.component.as_str(), action))?;
        Ok(())
    }

    /// Remove everything of the component, and check that it is gone.
    pub fn clear(&self) -> Result<()> {
        for name in self.names()? {
            // Frees the key at once.
            self.kga("setInactive", |m| m.append1(self.id(&name, "")))?;
        }
        // Drops inactive actions, then the empty component, also on disk.
        self.component_call("cleanUp")?;
        for name in self.names()? {
            self.kga("unregister", |m| {
                m.append2(self.component.as_str(), name.as_str())
            })?;
        }
        let left = self.names()?;
        if !left.is_empty() {
            bail!("still registered: {}", left.join(", "));
        }
        Ok(())
    }
}

impl Shortcuts for Kga {
    fn take(&self, k: SwallowKey) -> Result<Option<String>> {
        let name = label(k);
        let taken = self.register(&action(k), name, qt_key(k), &with_hold_keys(k))?;
        Ok(match taken {
            Taken::Yes => None,
            Taken::Owned(by) => Some(format!(
                "{name} is already used by a global shortcut ({by}), so Quick write cannot use it."
            )),
            Taken::No => Some(format!("KDE did not give {name} to Quick write.")),
        })
    }

    fn release(&self, k: SwallowKey) -> Result<()> {
        self.drop_action(&action(k), label(k))
    }

    fn remove_all(&self) -> Result<()> {
        self.clear()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn every_key_has_its_own_code_and_action() {
        let codes: BTreeSet<i32> = ALL.into_iter().map(qt_key).collect();
        assert_eq!(codes.len(), ALL.len());
        for k in ALL {
            assert_eq!(key_of(&action(k)), Some(k));
            assert!(is_seq(&seq(qt_key(k)), qt_key(k)));
        }
        assert_eq!(key_of("_k_session:claude-cu-abort-escape"), None);
        let (plain, ctrl) = (qt_key(SwallowKey::Return), qt_key(SwallowKey::CtrlReturn));
        assert!(!is_seq(&seq(plain), ctrl));
        assert!(with_hold_keys(SwallowKey::Escape).contains(&0x0500_0000));
        assert!(with_hold_keys(SwallowKey::Return).is_empty());
    }

    #[test]
    fn owners_leave_out_our_own() {
        let info = |component: &str, friendly: &str| -> ShortcutInfo {
            (
                "act".into(),
                "Do".into(),
                component.into(),
                friendly.into(),
                "default".into(),
                String::new(),
                Vec::new(),
                Vec::new(),
            )
        };
        let ours = component("com.anthropic.Claude");
        let abort = info("claude-cu-abort", "Claude: stop Computer Use");
        let infos = vec![info(&ours, FRIENDLY), abort.clone(), abort];
        let users = Users::sort(infos, vec![], &ours, |_| anyhow::Ok(true)).unwrap();
        assert_eq!(owners(&users.live), "Claude: stop Computer Use: Do");
        assert!(users.idle.is_empty());
    }

    /// A kglobalaccel that can refuse to answer.
    #[derive(Default)]
    struct Fake {
        registered: RefCell<BTreeSet<SwallowKey>>,
        users: BTreeSet<SwallowKey>,
        down: Cell<bool>,
    }

    impl Fake {
        fn up(&self) -> Result<()> {
            if self.down.get() {
                bail!("no answer");
            }
            Ok(())
        }
    }

    impl Shortcuts for &Fake {
        fn take(&self, k: SwallowKey) -> Result<Option<String>> {
            if self.users.contains(&k) {
                return Ok(Some("taken".into()));
            }
            // The worst case: registered, but the reply is lost.
            self.registered.borrow_mut().insert(k);
            self.up().map(|()| None)
        }
        fn release(&self, k: SwallowKey) -> Result<()> {
            self.up()?;
            self.registered.borrow_mut().remove(&k);
            Ok(())
        }
        fn remove_all(&self) -> Result<()> {
            self.up()?;
            self.registered.borrow_mut().clear();
            Ok(())
        }
    }

    use SwallowKey::{Escape, Return, Tab};

    #[test]
    fn a_failed_removal_is_an_error_and_is_finished_later() {
        let kga = Fake::default();
        let mut s = Swallow::new(&kga);
        s.set(&[Escape, Return]).unwrap();
        kga.down.set(true);
        assert!(s.set(&[]).is_err(), "not released, so not ok");
        assert!(s.set(&[]).is_err(), "still not");
        assert!(!s.holds(Escape), "no more events for a card that is gone");
        assert_eq!(kga.registered.borrow().len(), 2);
        s.retry();
        kga.down.set(false);
        s.retry();
        assert_eq!(kga.registered.borrow().len(), 2, "a pause between attempts");
        s.retry_at = None;
        s.retry();
        assert!(kga.registered.borrow().is_empty());
        assert!(s.set(&[]).is_ok());
    }

    #[test]
    fn a_partly_failed_change_ends_up_right() {
        let kga = Fake::default();
        let mut s = Swallow::new(&kga);
        s.set(&[Escape, Return]).unwrap();
        kga.down.set(true);
        assert!(s.set(&[Tab]).is_err());
        kga.down.set(false);
        s.retry();
        assert_eq!(*kga.registered.borrow(), BTreeSet::from([Tab]));
        assert!(s.holds(Tab) && !s.holds(Return));
    }

    #[test]
    fn leftovers_go_first_and_a_restart_registers_again() {
        let kga = Fake::default();
        kga.registered.borrow_mut().insert(Return);
        let mut s = Swallow::new(&kga);
        s.retry();
        assert!(kga.registered.borrow().is_empty(), "a killed predecessor's");
        s.set(&[Escape]).unwrap();
        kga.registered.borrow_mut().clear();
        s.forget();
        s.retry();
        assert!(kga.registered.borrow().contains(&Escape));
    }

    #[test]
    fn a_users_key_is_left_alone() {
        let kga = Fake {
            users: BTreeSet::from([Tab]),
            ..Fake::default()
        };
        let mut s = Swallow::new(&kga);
        assert_eq!(s.set(&[Escape, Tab]).unwrap(), ["taken"]);
        assert_eq!(s.set(&[Escape, Tab]).unwrap(), ["taken"], "sent again");
        // Not ours, so its presses are not reported as ours.
        assert!(!s.holds(Tab));
    }

    #[test]
    fn keys_go_back_when_the_app_hangs() {
        let kga = Fake::default();
        let mut s = Swallow::new(&kga);
        s.set(&[Escape, Return]).unwrap();
        let now = Instant::now();
        assert!(!s.expire(now + LEASE / 2));
        // Asked again: the time starts over (`set` stamps it itself).
        s.set(&[Escape, Return]).unwrap();
        assert!(s.expire(now + LEASE * 2));
        assert!(kga.registered.borrow().is_empty());
        assert!(!s.expire(now + LEASE * 9), "once");
        // A failed removal is finished by `retry`, as always.
        s.set(&[Escape]).unwrap();
        kga.down.set(true);
        assert!(s.expire(Instant::now() + LEASE * 2));
        kga.down.set(false);
        s.retry();
        assert!(kga.registered.borrow().is_empty());
    }

    #[test]
    fn lent_keys_come_back_as_asked_for_by_then() {
        let kga = Fake::default();
        let mut s = Swallow::new(&kga);
        s.set(&[Escape, Return]).unwrap();
        s.suspend(true).unwrap();
        assert!(kga.registered.borrow().is_empty());
        s.set(&[Escape, Tab]).unwrap();
        assert!(kga.registered.borrow().is_empty(), "still lent");
        s.suspend(false).unwrap();
        assert_eq!(*kga.registered.borrow(), BTreeSet::from([Escape, Tab]));
    }

    #[test]
    fn a_key_given_back_while_pressed_is_released_once() {
        let kga = Fake::default();
        let mut s = Swallow::new(&kga);
        s.set(&[Escape, Return]).unwrap();
        assert!(s.edge(Escape, true) && s.edge(Return, true) && s.edge(Return, false));
        assert!(!s.edge(Tab, true), "not asked for");
        assert!(s.let_go().is_empty());
        s.set(&[]).unwrap();
        assert_eq!(s.let_go(), [Escape]);
        assert!(!s.edge(Escape, false), "a late release is not a second one");
        assert!(s.let_go().is_empty());
    }

    #[test]
    fn profiles_have_their_own_component() {
        assert_ne!(component("a.Claude"), component("a.Claude-work"));
    }
}
