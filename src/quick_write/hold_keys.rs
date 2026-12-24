//! Hold keys that are not modifiers (F8, Pause, ...): session shortcuts in
//! kglobalaccel, which says when such a key goes down and up and keeps it away
//! from applications. Modifiers stay with the listen-only watcher ([`keys`]),
//! which never sees a key that a global shortcut took.
//!
//! [`HoldShortcuts`] registers them, one action per role, in a component beside
//! the one of [`swallow`]. [`Arbiter`] turns the signals into holds and lets
//! only one of the two sources hold at a time.
//!
//! [`keys`]: super::keys
//! [`swallow`]: super::swallow

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::hold::{Combo, Do, HoldKey, HoldMachine, KeyEvent, MAX_HOLD, Roles, delay, parse_combo};
use super::proto::{Code, Event, Refused, Role};
use super::swallow::{Kga, Taken};

const PREFIX: &str = "_k_session:quick-write-hold-";
const ROLES: [Role; 3] = [Role::Dictate, Role::Talk, Role::Card];

pub fn component(app_id: &str) -> String {
    format!("claude-quick-write-hold-{app_id}")
}

fn action(role: Role) -> String {
    format!("{PREFIX}{}", role.as_str())
}

/// The names of all actions that can be registered.
pub fn actions() -> Vec<String> {
    ROLES.into_iter().map(action).collect()
}

pub fn role_of(action: &str) -> Option<Role> {
    let name = action.strip_prefix(PREFIX)?;
    ROLES.into_iter().find(|r| r.as_str() == name)
}

/// What System Settings shows for the shortcut.
fn friendly(role: Role) -> &'static str {
    match role {
        Role::Dictate => "Dictate",
        Role::Talk => "Speak",
        Role::Card => "Type",
    }
}

// ------------------------------------------------------------------- keys

/// What became of each role that a `set-keys` names.
pub type Report = BTreeMap<Role, Result<Combo, Refused>>;

/// `Qt::Key`, for the keys that kglobalaccel is asked for.
fn qt_key(key: HoldKey) -> Option<i32> {
    Some(match key {
        HoldKey::F(n @ 1..=12) => 0x0100_002f + i32::from(n),
        HoldKey::Pause => 0x0100_0008,
        HoldKey::ScrollLock => 0x0100_0026,
        HoldKey::Insert => 0x0100_0006,
        HoldKey::Menu => 0x0100_0055,
        _ => return None,
    })
}

/// The key of a combination that is no modifier; it is always alone.
fn plain_key(combo: &Combo) -> Option<HoldKey> {
    combo.first().copied().filter(|k| !k.is_modifier())
}

/// The keys by role, or why a role cannot have what was asked for on any KDE.
/// Roles that are off are not in it.
pub fn read(named: [(Role, &str); 3]) -> Report {
    let mut out = Report::new();
    for (role, name) in named {
        let combo = match parse_combo(name) {
            Ok(None) => continue,
            Ok(Some(c)) => c,
            Err(e) => {
                out.insert(role, Err(Refused::new(Code::Unsupported, e)));
                continue;
            }
        };
        let other = out.iter().find(|(_, c)| c.as_ref() == Ok(&combo));
        let key = if let Some((other, _)) = other {
            let why = format!("the same key as {}", other.as_str());
            Err(Refused::new(Code::SameKey, why))
        } else if plain_key(&combo).is_some_and(|k| qt_key(k).is_none()) {
            let why = "KDE does not know this key by name. Use a key from F1 to F10.";
            Err(Refused::new(Code::Unsupported, why))
        } else {
            Ok(combo)
        };
        out.insert(role, key);
    }
    out
}

/// The roles whose key is taken here, and those that are left to the watcher.
pub fn split(report: &Report) -> (BTreeMap<Role, HoldKey>, BTreeMap<Role, Combo>) {
    let (mut taken, mut watched) = (BTreeMap::new(), BTreeMap::new());
    for (role, combo) in report {
        let Ok(combo) = combo else { continue };
        match plain_key(combo) {
            Some(key) => drop(taken.insert(*role, key)),
            None => drop(watched.insert(*role, combo.clone())),
        }
    }
    (taken, watched)
}

/// The `set-keys` answer.
pub fn answer(report: &Report) -> Value {
    let mut bound = Vec::new();
    let (mut refused, mut detail) = (Map::new(), Map::new());
    for (role, r) in report {
        let name = role.as_str();
        match r {
            Ok(combo) => {
                bound.push(name);
                let cost = plain_key(combo).map_or("shared", |_| "taken");
                detail.insert(name.into(), json!({ "cost": cost }));
            }
            Err(r) => {
                refused.insert(name.into(), json!(r.why));
                if let Some(code) = r.code {
                    let mut d = json!({ "code": code.as_str() });
                    if let Some(owner) = &r.owner {
                        d["owner"] = json!(owner);
                    }
                    detail.insert(name.into(), d);
                }
            }
        }
    }
    json!({"bound": bound, "refused": refused, "detail": detail})
}

// ----------------------------------------------------------- registration

/// What [`HoldShortcuts`] needs from the desktop.
pub trait Shortcuts {
    fn take(&self, role: Role, key: HoldKey) -> Result<Taken>;
    fn release(&self, role: Role) -> Result<()>;
    /// Who came back for a key of ours that they did not use when it was taken.
    fn overtaken(&self, role: Role) -> Result<Option<String>>;
    /// Remove everything of ours, and check that it is gone. Idempotent.
    fn remove_all(&self) -> Result<()>;
}

impl Shortcuts for Kga {
    fn take(&self, role: Role, key: HoldKey) -> Result<Taken> {
        let Some(code) = qt_key(key) else {
            return Ok(Taken::No);
        };
        self.register(&action(role), friendly(role), code, &[])
    }

    fn release(&self, role: Role) -> Result<()> {
        self.drop_action(&action(role), friendly(role))
    }

    fn overtaken(&self, role: Role) -> Result<Option<String>> {
        Kga::overtaken(self, &action(role))
    }

    fn remove_all(&self) -> Result<()> {
        self.clear()
    }
}

const RETRY: Duration = Duration::from_secs(1);

fn owned(key: HoldKey, owner: String) -> Refused {
    let text = format!("{} is already used by {owner}", key.label());
    let mut why = Refused::new(Code::Owned, text);
    why.owner = Some(owner);
    why
}

/// Keeps the registered hold keys in line with what was asked for. A key that
/// stays registered by mistake is dead in every application: nothing counts as
/// released before kglobalaccel said so, and failures are tried again.
pub struct HoldShortcuts<S: Shortcuts> {
    keys: S,
    asked: BTreeMap<Role, HoldKey>,
    /// Keys that are registered.
    held: BTreeMap<Role, HoldKey>,
    refused: BTreeMap<Role, Refused>,
    /// The keys are lent to somebody else for a moment: none is registered.
    suspended: bool,
    /// Everything is as asked. `false` at the start: a killed predecessor can
    /// have left something.
    done: bool,
    /// kglobalaccel holds nothing but `held`.
    clean: bool,
    retry_at: Option<Instant>,
}

impl<S: Shortcuts> HoldShortcuts<S> {
    pub fn new(keys: S) -> Self {
        Self {
            keys,
            asked: BTreeMap::new(),
            held: BTreeMap::new(),
            refused: BTreeMap::new(),
            suspended: false,
            done: false,
            clean: false,
            retry_at: None,
        }
    }

    /// kglobalaccel was restarted: nothing of ours is registered any more.
    pub fn forget(&mut self) {
        self.held.clear();
        self.done = false;
        self.clean = false;
    }

    /// The roles that have a key which works, or will when it is given back.
    pub fn serves(&self) -> Roles {
        let refused = self.refusals();
        let works = self.asked.iter().filter(|(r, _)| !refused.contains_key(r));
        Roles(works.map(|(r, k)| (*r, Combo::from([*k]))).collect())
    }

    /// The roles without a key as of now, and why. A key counts only when
    /// kglobalaccel confirmed this very one.
    pub fn refusals(&self) -> BTreeMap<Role, Refused> {
        let mut out = self.refused.clone();
        if self.suspended {
            return out;
        }
        for (role, key) in &self.asked {
            if self.held.get(role) != Some(key) {
                let why = "KDE does not answer about global shortcuts".to_owned();
                out.entry(*role).or_insert(why.into());
            }
        }
        out
    }

    /// Take exactly these keys. [`Self::refusals`] says what came of it.
    pub fn set(&mut self, keys: BTreeMap<Role, HoldKey>) {
        // A key that was somebody else's can be free by now.
        if keys != self.asked || !self.refused.is_empty() {
            self.done = false;
            self.refused
                .retain(|r, _| self.suspended && keys.contains_key(r));
        }
        self.asked = keys;
        if let Err(e) = self.apply() {
            super::log(format!("hold keys: {e:#}"));
        }
    }

    /// Release the keys until this is called with `false`.
    pub fn suspend(&mut self, on: bool) -> Result<()> {
        if self.suspended != on {
            self.suspended = on;
            self.done = false;
        }
        self.apply()
    }

    /// Give up the keys whose other user is back: KDE does not send them to us
    /// any more, and a role must not count as bound then.
    fn give_way(&mut self) -> Result<()> {
        for (role, key) in self.held.clone() {
            if let Some(owner) = self.keys.overtaken(role)? {
                self.keys.release(role)?;
                self.held.remove(&role);
                self.refused.insert(role, owned(key, owner));
            }
        }
        Ok(())
    }

    /// Finish what failed, and look whether the keys are still ours. Called
    /// regularly.
    pub fn retry(&mut self) {
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let started = Instant::now();
        let result = if self.done {
            self.give_way()
        } else {
            self.apply()
        };
        if let Err(e) = result {
            super::log(format!("hold keys: {e:#}"));
            self.retry_at = Some(Instant::now() + RETRY.max(started.elapsed() * 3));
        }
    }

    fn apply(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let nothing = BTreeMap::new();
        let want = if self.suspended {
            &nothing
        } else {
            &self.asked
        };
        if !self.clean || want.is_empty() {
            self.keys.remove_all()?;
            self.held.clear();
            self.clean = true;
        }
        for (role, key) in self.held.clone() {
            // Also a key that only changes its role.
            if want.get(&role) != Some(&key) {
                self.keys.release(role)?;
                self.held.remove(&role);
            }
        }
        if !self.suspended {
            self.refused.clear();
        }
        for (role, key) in want {
            if self.held.contains_key(role) {
                continue;
            }
            // Until it says yes or no, it may be registered.
            self.clean = false;
            match self.keys.take(*role, *key)? {
                Taken::Yes => {
                    self.held.insert(*role, *key);
                }
                Taken::Owned(owner) => {
                    self.refused.insert(*role, owned(*key, owner));
                }
                Taken::No => {
                    let text = format!("KDE did not give {} to Quick write", key.label());
                    self.refused
                        .insert(*role, Refused::new(Code::Unsupported, text));
                }
            }
            self.clean = true;
        }
        self.done = true;
        Ok(())
    }
}

// ----------------------------------------------------------------- holds

/// A signal of kglobalaccel about one of our keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Down,
    /// Still down. Comes with the keyboard's repeat rate.
    Repeat,
    /// Up, or (up to Plasma 6.8.3) any other key went up or another shortcut
    /// fired.
    Up,
}

pub enum In {
    /// A `hold` or `stray` line of the watcher.
    Watcher(Value),
    /// The watcher saw another key while ours was down.
    Other,
    Key(Role, Edge),
    /// Another shortcut of ours (Escape, ...) went down.
    Shortcut,
    /// The roles served here. A change ends a running hold.
    Roles(Roles),
    /// Another window got the keyboard.
    Focus,
    /// The keys are taken away on purpose (lock, recording).
    Reset,
    /// kglobalaccel is gone: how the hold went on is not known.
    Lost,
    /// The answer to [`Act::Look`] for the press that began then.
    Looked(Instant, Option<Awake>),
    /// Tells the watcher that a key of ours is down.
    Link(Box<dyn Fn(bool) + Send>),
    End,
}

#[derive(Debug, PartialEq)]
enum Act {
    Say(Value),
    /// Tell the watcher.
    Down(bool),
    /// The press of then gives no sign: [`look`] whether KWin is awake. How far
    /// apart its repeat signals were.
    Look(Instant, Option<Duration>),
}

/// How long the end of a press waits for the signal that explains it: up to
/// Plasma 6.8.3 another shortcut ends ours first and reports itself right after.
const SETTLE: Duration = Duration::from_millis(20);

/// The keyboard repeats only the key that was pressed last. A hold key that
/// went silent this long before it came up was not the last one. Nothing else
/// tells of a letter. Only for a Plasma that needs it ([`Arbiter::own_release`]):
/// KWin 6.7.2 itself was seen being silent for 476 ms, 6.8.4 for 69 ms.
const SILENT: Duration = Duration::from_millis(400);

/// No signal at all for this long while the key is down: its release may be
/// lost. KWin reports none while the window with the keyboard inhibits global
/// shortcuts (a virtual machine, a remote desktop), and the microphone would
/// stay open. Not enough by itself: KWin may be busy, or not repeat keys.
const QUIET: Duration = Duration::from_secs(2);
/// An inhibitor that follows a new window comes at most this long after it.
const FOLLOWS: Duration = Duration::from_millis(500);

struct Press {
    role: Role,
    at: Instant,
    /// The first and the last repeat signal, and how many there were.
    repeats: Option<(Instant, Instant, u32)>,
    /// kglobalaccel said "up" then; not judged yet.
    up: Option<Instant>,
    /// Another key was pressed.
    spoiled: bool,
    /// The keyboard layout lets this key repeat. A layout can say no, as it does
    /// for modifiers.
    repeating: bool,
    /// When to look at a silence next. `None`: a look is under way, or KDE does
    /// not repeat keys and silence says nothing.
    look: Option<Instant>,
    /// When other windows got the keyboard meanwhile.
    moves: Vec<Instant>,
}

impl Press {
    /// The last sign that the key is down.
    fn sign(&self) -> Instant {
        self.repeats.map_or(self.at, |(_, last, _)| last)
    }

    /// Whatever got lost: nothing is held longer.
    fn limit(&self) -> Instant {
        self.at + delay(self.role) + MAX_HOLD
    }

    /// How long a key that is down can be silent. `None`: for ever.
    fn expected(&self, keyboard: Option<Repetition>) -> Option<Duration> {
        Some(match (self.period(), keyboard) {
            // What was seen counts more than what is set.
            (Some(period), _) => period * 4,
            (None, Some(k)) if self.repeats.is_some() => k.period * 4,
            (None, Some(k)) if self.repeating => k.delay + k.period * 4,
            (None, _) => return None,
        })
    }

    fn repeat(&mut self, now: Instant) {
        self.repeats = Some(match self.repeats {
            None => (now, now, 1),
            Some((first, _, n)) => (first, now, n + 1),
        });
        self.look = Some(now + QUIET);
    }

    /// The distance of the repeat signals, once there are enough.
    fn period(&self) -> Option<Duration> {
        let (first, last, n @ 3..) = self.repeats? else {
            return None;
        };
        Some((last - first) / (n - 1))
    }

    /// Was another key pressed well before `then`? Not known without a few
    /// signals or what the keyboard does: the user can have turned the repetition
    /// off.
    fn went_silent(&self, then: Instant, keyboard: Option<Repetition>) -> bool {
        self.expected(keyboard).is_some_and(|expected| {
            then.saturating_duration_since(self.sign()) > SILENT.max(expected)
        })
    }

    /// Did another window silence the key? Not one that came when the key was
    /// silent already: that hold was cancelled, as when it is released then.
    fn moved(&self, keyboard: Option<Repetition>) -> bool {
        let sign = self.sign();
        let mut moves = self.moves.iter();
        moves.any(|t| *t + FOLLOWS > sign && !self.went_silent(*t, keyboard))
    }
}

/// Holds of keys that kglobalaccel took, and one hold at a time for both
/// sources: a key of the one source is just another key for a hold of the
/// other.
struct Arbiter {
    machine: HoldMachine,
    roles: Roles,
    press: Option<Press>,
    /// Released before its hold began. A repeat signal now means that it was
    /// another key's release: the user typed on into the hold key.
    tapped: Option<(Role, Instant)>,
    /// The watcher's hold that the app knows of, and whether it is spoiled.
    watcher: Option<bool>,
    /// The watcher's current hold is kept from the app.
    muted: bool,
    /// The release that KDE reports is the key's own (Plasma 6.8.4 and later).
    /// Before, any key that comes up ends the hold, also a letter, and the
    /// silence before a release has nothing to add.
    own_release: bool,
    /// Keys that were seen repeating.
    repeating: BTreeSet<HoldKey>,
}

impl Arbiter {
    fn new(own_release: bool) -> Self {
        Self {
            machine: HoldMachine::new(true),
            roles: Roles::default(),
            press: None,
            tapped: None,
            watcher: None,
            muted: false,
            own_release,
            repeating: BTreeSet::new(),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let Some(p) = &self.press else {
            return self.machine.deadline();
        };
        match p.up {
            Some(up) => Some(up + SETTLE),
            None => [self.machine.deadline(), p.look, Some(p.limit())]
                .into_iter()
                .flatten()
                .min(),
        }
    }

    fn tick(&mut self, now: Instant) -> Vec<Act> {
        if self.deadline().is_none_or(|t| now < t) {
            return Vec::new();
        }
        let Some(p) = &mut self.press else {
            return say(self.machine.tick(now));
        };
        if let Some(up) = p.up {
            let other = self.own_release && p.went_silent(up, None);
            return self.end(up, other);
        }
        if now >= p.limit() {
            return self.reset();
        }
        let look = p.look.take_if(|t| now >= *t).is_some();
        let look = look.then(|| Act::Look(p.at, p.period()));
        let mut out = say(self.machine.tick(now));
        out.extend(look);
        out
    }

    /// The key was silent for [`QUIET`]. It is up, or another key was pressed,
    /// when KWin was awake all the time and still did not repeat it.
    fn looked(&mut self, press: Instant, awake: Option<Awake>, now: Instant) -> Vec<Act> {
        let Some(p) = &mut self.press else {
            return Vec::new();
        };
        if p.at != press || p.up.is_some() {
            return Vec::new();
        }
        let Some(awake) = awake else {
            p.look = Some(now + QUIET);
            return Vec::new();
        };
        let sign = p.sign();
        let Some(expected) = p.expected(awake.repetition) else {
            return Vec::new();
        };
        let quiet = expected.max(QUIET);
        if sign >= awake.since || now < sign + quiet {
            p.look = Some(sign + quiet);
            return Vec::new();
        }
        // The user went to another window: what was said until then counts, as
        // with a release that was seen. Else it was a letter.
        let moved = p.moved(awake.repetition);
        p.spoiled = true;
        self.end(now, !moved)
    }

    /// The press is over since `up`; `other`: another key ended it.
    fn end(&mut self, up: Instant, other: bool) -> Vec<Act> {
        let Some(p) = self.press.take() else {
            return Vec::new();
        };
        let mut out = if other {
            say(self.machine.event(KeyEvent::Stray, up))
        } else {
            Vec::new()
        };
        let before = self.machine.in_hold();
        let end = say(self.machine.event(KeyEvent::Release, up));
        let tap = !other && !p.spoiled && !before && end.is_empty();
        self.tapped = tap.then_some((p.role, p.at));
        out.extend(end);
        out.push(Act::Down(false));
        out
    }

    fn reset(&mut self) -> Vec<Act> {
        self.tapped = None;
        let mut out = say(self.machine.reset());
        if self.press.take().is_some() {
            out.push(Act::Down(false));
        }
        out
    }

    fn begin(&mut self, role: Role, at: Instant, now: Instant) -> Vec<Act> {
        let key: Option<HoldKey> = self
            .roles
            .0
            .get(&role)
            .and_then(|c| c.iter().next().copied());
        let Some(key) = key else { return Vec::new() };
        self.tapped = None;
        let mut out = vec![Act::Down(true)];
        out.extend(say(self
            .machine
            .event(KeyEvent::Press { key, with: None }, at)));
        self.press = Some(Press {
            role,
            at,
            repeats: None,
            up: None,
            spoiled: false,
            repeating: matches!(key, HoldKey::F(_)) || self.repeating.contains(&key),
            look: Some(at + QUIET),
            moves: Vec::new(),
        });
        out.extend(say(self.machine.tick(now)));
        out
    }

    fn down(&mut self, role: Role, now: Instant) -> Vec<Act> {
        match &self.press {
            // Its release was never reported, or is being judged.
            Some(p) if p.role == role => {
                let mut out = match p.up {
                    Some(up) => self.end(up, false),
                    None => self.reset(),
                };
                out.extend(self.begin(role, now, now));
                out
            }
            Some(_) => self.other(now),
            None => match self.watcher {
                Some(true) => Vec::new(),
                Some(false) => {
                    self.watcher = Some(true);
                    vec![Act::Say(Event::Stray.to_value())]
                }
                None => self.begin(role, now, now),
            },
        }
    }

    /// Any key but the one that is down.
    fn other(&mut self, now: Instant) -> Vec<Act> {
        self.tapped = None;
        let Some(p) = &mut self.press else {
            return Vec::new();
        };
        p.spoiled = true;
        match p.up {
            Some(up) => self.end(up, true),
            None => say(self.machine.event(KeyEvent::Stray, now)),
        }
    }

    fn key(&mut self, role: Role, edge: Edge, now: Instant) -> Vec<Act> {
        match edge {
            Edge::Down => self.down(role, now),
            Edge::Repeat => match (&mut self.press, self.tapped) {
                (Some(p), _) if p.role == role && p.up.is_none() => {
                    p.repeat(now);
                    self.repeating.extend(plain_key(&self.roles.0[&role]));
                    Vec::new()
                }
                // Down since then: the hold is due unless its delay is not over.
                (None, Some((r, at))) if r == role && self.watcher.is_none() => {
                    self.begin(role, at.max(now - delay(role)), now)
                }
                _ => Vec::new(),
            },
            Edge::Up => {
                if let Some(p) = &mut self.press
                    && p.role == role
                    && p.up.is_none()
                {
                    p.up = Some(now);
                }
                Vec::new()
            }
        }
    }

    fn watched(&mut self, v: Value, now: Instant) -> Vec<Act> {
        match (v["ev"].as_str(), v["down"].as_bool()) {
            (Some("hold"), Some(true)) => {
                if self.press.is_some() {
                    self.muted = true;
                    return self.other(now);
                }
                self.tapped = None;
                self.watcher = Some(false);
            }
            (Some("hold"), _) => {
                if std::mem::take(&mut self.muted) {
                    return Vec::new();
                }
                if self.watcher.take().is_none() {
                    // It was still on its way when the watcher was stopped.
                    return Vec::new();
                }
            }
            _ if self.muted || self.watcher.is_none() => return Vec::new(),
            _ => {
                if self.watcher.replace(true) == Some(true) {
                    return Vec::new();
                }
            }
        }
        vec![Act::Say(v)]
    }

    fn handle(&mut self, m: In, now: Instant) -> Vec<Act> {
        // What was due before this came.
        let mut out = match m {
            // Explains the end that is being judged.
            In::Shortcut | In::Other | In::Key(..) => Vec::new(),
            _ => self.tick(now),
        };
        out.extend(match m {
            In::Watcher(v) => self.watched(v, now),
            In::Other | In::Shortcut => self.other(now),
            In::Key(role, edge) => self.key(role, edge, now),
            In::Roles(roles) if roles == self.roles => Vec::new(),
            In::Roles(roles) => {
                let out = self.reset();
                self.roles = roles.clone();
                self.machine.set_roles(roles);
                out
            }
            In::Focus => {
                if let Some(p) = &mut self.press {
                    p.moves.push(now);
                }
                Vec::new()
            }
            In::Reset | In::End => self.reset(),
            In::Lost => {
                // Its end was not seen: nobody may type what was said so far.
                let mut out = if self.press.is_some() {
                    say(self.machine.event(KeyEvent::Stray, now))
                } else {
                    Vec::new()
                };
                out.extend(self.reset());
                out
            }
            In::Looked(press, awake) => self.looked(press, awake, now),
            In::Link(_) => Vec::new(),
        });
        out
    }
}

/// Every other key is watched all the time, as far as KDE shows it.
fn say(todo: Vec<Do>) -> Vec<Act> {
    let emit = |d| match d {
        Do::Emit(e) => Some(Act::Say(Event::to_value(&e))),
        _ => None,
    };
    todo.into_iter().filter_map(emit).collect()
}

// ------------------------------------------------------------ a silent key

/// How KWin repeats a key that is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repetition {
    delay: Duration,
    period: Duration,
}

impl Repetition {
    /// `wl_keyboard.repeat_info`; `None`: it does not.
    fn new(rate: i32, delay: i32) -> Option<Self> {
        let (rate, delay) = (u32::try_from(rate).ok()?, u64::try_from(delay).ok()?);
        (rate > 0 && delay > 0).then(|| Self {
            delay: Duration::from_millis(delay),
            period: Duration::from_secs(1) / rate,
        })
    }
}

/// KWin worked through its events again and again since then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Awake {
    pub since: Instant,
    pub repetition: Option<Repetition>,
}

/// Answers in a row, their distance, and how long one may take. All of KWin's
/// input, the repetition included, runs in the thread that answers.
const ANSWERS: u32 = 6;
const ANSWER_EVERY: Duration = Duration::from_millis(100);
const ANSWER_FAST: Duration = Duration::from_millis(150);
/// Then the next look has to do.
const LOOK_LIMIT: Duration = Duration::from_secs(5);

/// Wait until KWin was awake for a while, in which it had to repeat a key;
/// `None`: it was not. `period`: how often it did. `ask` waits for an answer of
/// KWin.
fn awake(
    period: Option<Duration>,
    mut ask: impl FnMut() -> Result<Option<Repetition>>,
) -> Option<Awake> {
    let end = Instant::now() + LOOK_LIMIT;
    let (mut since, mut row) = (Instant::now(), 0);
    let mut last = since;
    while last < end {
        let asked = Instant::now();
        let repetition = ask().ok()?;
        let now = Instant::now();
        // Also when this process itself was held up.
        if now - asked > ANSWER_FAST || asked - last > ANSWER_EVERY + ANSWER_FAST {
            (since, row) = (now, 0);
        }
        row += 1;
        last = now;
        let period = period.or(repetition.map(|r| r.period)).unwrap_or_default();
        if row > ANSWERS && now - since > period * 3 {
            return Some(Awake { since, repetition });
        }
        std::thread::sleep(ANSWER_EVERY);
    }
    None
}

/// Look at KWin itself, over a connection of its own.
pub fn look(period: Option<Duration>) -> Option<Awake> {
    let mut keyboard = super::conn::Keyboard::connect()
        .inspect_err(|e| super::log(format!("hold keys: {e:#}")))
        .ok()?;
    awake(period, || {
        let (rate, delay) = keyboard.repeat_info()?;
        Ok(Repetition::new(rate, delay))
    })
}

/// The arbiter on its own thread: a busy main loop must not delay a hold.
pub struct Holds {
    tx: Sender<(In, Instant)>,
    thread: Option<JoinHandle<()>>,
}

/// Sends to the arbiter, with the time it happened.
#[derive(Clone)]
pub struct HoldTx(Sender<(In, Instant)>);

impl HoldTx {
    pub fn send(&self, m: In) {
        let _ = self.0.send((m, Instant::now()));
    }
}

impl Holds {
    /// `out`: the `hold` and `stray` lines for the app. `own_release`: see
    /// [`Arbiter::own_release`].
    pub fn start(
        own_release: bool,
        look: fn(Option<Duration>) -> Option<Awake>,
        out: impl Fn(Value) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<(In, Instant)>();
        // `stop` ends the thread, not a closed channel.
        let answers = HoldTx(tx.clone());
        let thread = std::thread::Builder::new()
            .name("holds".into())
            .spawn(move || {
                let mut arbiter = Arbiter::new(own_release);
                let mut link: Option<Box<dyn Fn(bool) + Send>> = None;
                loop {
                    let next = match arbiter.deadline() {
                        // What is waiting comes before the timer: a release
                        // that is there already must not follow its hold.
                        Some(t) => rx.try_recv().or_else(|_| {
                            rx.recv_timeout(t.saturating_duration_since(Instant::now()))
                        }),
                        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    let mut end = false;
                    let acts = match next {
                        Ok((In::Link(to), _)) => {
                            link = Some(to);
                            Vec::new()
                        }
                        Ok((m, at)) => {
                            end = matches!(m, In::End);
                            arbiter.handle(m, at)
                        }
                        Err(RecvTimeoutError::Timeout) => arbiter.tick(Instant::now()),
                        Err(RecvTimeoutError::Disconnected) => return,
                    };
                    for a in acts {
                        match a {
                            Act::Say(v) => out(v),
                            Act::Down(on) => {
                                if let Some(tell) = &link {
                                    tell(on);
                                }
                            }
                            Act::Look(press, period) => {
                                // KWin can hang.
                                let to = answers.clone();
                                std::thread::spawn(move || {
                                    to.send(In::Looked(press, look(period)));
                                });
                            }
                        }
                    }
                    if end {
                        return;
                    }
                }
            })?;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    pub fn tx(&self) -> HoldTx {
        HoldTx(self.tx.clone())
    }

    /// Ends a running hold; its last lines are out when this returns.
    pub fn stop(&mut self) {
        self.tx().send(In::End);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Holds {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    use Edge::{Down, Repeat, Up};
    use Role::{Card, Dictate, Talk};

    fn roles(talk: &str, card: &str, dictate: &str) -> Report {
        read([(Dictate, dictate), (Talk, talk), (Card, card)])
    }

    #[test]
    fn keys_go_to_the_source_that_can_serve_them() {
        let r = roles("right-control+right-shift", "pause", "f8");
        let (taken, watched) = split(&r);
        assert_eq!(
            taken,
            BTreeMap::from([(Dictate, HoldKey::F(8)), (Card, HoldKey::Pause)])
        );
        assert_eq!(watched.keys().collect::<Vec<_>>(), [&Talk]);
        assert_eq!(
            answer(&r),
            json!({
                "bound": ["dictate", "talk", "card"],
                "refused": {},
                "detail": {
                    "dictate": {"cost": "taken"},
                    "talk": {"cost": "shared"},
                    "card": {"cost": "taken"}
                }
            })
        );
        let v = answer(&roles("f8", "f13", "f8"));
        assert_eq!(v["bound"], json!(["dictate"]));
        assert_eq!(v["refused"]["talk"], "the same key as dictate");
        assert_eq!(v["detail"]["talk"]["code"], "same-key");
        assert_eq!(v["detail"]["card"]["code"], "unsupported");
        for bad in ["a", "ctrl+alt+d", "f8+right-control", "escape"] {
            let v = answer(&roles("off", "off", bad));
            assert_eq!(v["detail"]["dictate"]["code"], "unsupported", "{bad}");
        }
        assert!(roles("off", "", "off").is_empty());
    }

    #[test]
    fn qt_codes() {
        assert_eq!(qt_key(HoldKey::F(1)), Some(0x0100_0030));
        assert_eq!(qt_key(HoldKey::F(8)), Some(0x0100_0037));
        assert_eq!(qt_key(HoldKey::F(12)), Some(0x0100_003b));
        assert_eq!(qt_key(HoldKey::F(13)), None);
        assert_eq!(qt_key(HoldKey::RightControl), None);
        for r in ROLES {
            assert_eq!(role_of(&action(r)), Some(r));
        }
        assert_eq!(role_of("_k_session:quick-write-escape"), None);
    }

    // ------------------------------------------------------- registration

    #[derive(Default)]
    struct Fake {
        registered: RefCell<BTreeMap<Role, HoldKey>>,
        users: RefCell<BTreeMap<HoldKey, String>>,
        /// Users that let a key go and came back after we took it.
        back: RefCell<BTreeMap<Role, String>>,
        down: Cell<bool>,
        /// It answers, but gives nothing back.
        stuck: Cell<bool>,
        takes: Cell<u32>,
    }

    impl Fake {
        fn up(&self) -> Result<()> {
            anyhow::ensure!(!self.down.get(), "no answer");
            Ok(())
        }
    }

    impl Shortcuts for &Fake {
        fn take(&self, role: Role, key: HoldKey) -> Result<Taken> {
            if let Some(owner) = self.users.borrow().get(&key) {
                return Ok(Taken::Owned(owner.clone()));
            }
            self.takes.set(self.takes.get() + 1);
            // The worst case: registered, but the reply is lost.
            self.registered.borrow_mut().insert(role, key);
            self.up().map(|()| Taken::Yes)
        }
        fn release(&self, role: Role) -> Result<()> {
            self.up()?;
            anyhow::ensure!(!self.stuck.get(), "not released");
            self.registered.borrow_mut().remove(&role);
            Ok(())
        }
        fn overtaken(&self, role: Role) -> Result<Option<String>> {
            self.up()?;
            Ok(self.back.borrow().get(&role).cloned())
        }
        fn remove_all(&self) -> Result<()> {
            self.up()?;
            self.registered.borrow_mut().clear();
            Ok(())
        }
    }

    const F8: HoldKey = HoldKey::F(8);
    const F9: HoldKey = HoldKey::F(9);

    #[test]
    fn a_key_of_somebody_else_names_its_owner_and_is_tried_again() {
        let kga = Fake::default();
        let present = "KWin: Present Windows".to_owned();
        kga.users.borrow_mut().insert(F9, present.clone());
        let mut s = HoldShortcuts::new(&kga);
        let want = BTreeMap::from([(Dictate, F8), (Card, F9)]);
        s.set(want.clone());
        let refused = s.refusals();
        assert_eq!(refused[&Card].owner.as_ref(), Some(&present));
        assert_eq!(
            refused[&Card].why,
            "F9 is already used by KWin: Present Windows"
        );
        assert_eq!(s.serves().0.keys().collect::<Vec<_>>(), [&Dictate]);
        assert_eq!(*kga.registered.borrow(), BTreeMap::from([(Dictate, F8)]));
        kga.users.borrow_mut().clear();
        s.set(want.clone());
        assert!(s.refusals().is_empty());
        let takes = kga.takes.get();
        s.set(want);
        assert_eq!(kga.takes.get(), takes, "the same keys again: no call");
    }

    #[test]
    fn a_key_whose_other_user_comes_back_is_given_up() {
        let kga = Fake::default();
        let mut s = HoldShortcuts::new(&kga);
        let want = BTreeMap::from([(Dictate, F8), (Card, F9)]);
        s.set(want.clone());
        s.retry();
        assert!(s.refusals().is_empty(), "nobody came");
        let owner = "Some App: x".to_owned();
        kga.back.borrow_mut().insert(Dictate, owner.clone());
        kga.down.set(true);
        s.retry();
        assert!(s.refusals().is_empty(), "no answer is no news");
        // Not released: it still counts as held, and is tried again.
        kga.down.set(false);
        kga.stuck.set(true);
        s.retry_at = None;
        s.retry();
        assert!(s.refusals().is_empty());
        assert_eq!(kga.registered.borrow().len(), 2);
        kga.stuck.set(false);
        s.retry();
        assert_eq!(kga.registered.borrow().len(), 2, "a pause between attempts");
        s.retry_at = None;
        s.retry();
        let refused = s.refusals();
        assert_eq!(refused[&Dictate].why, "F8 is already used by Some App: x");
        assert_eq!(refused[&Dictate].owner, Some(owner));
        assert_eq!(*kga.registered.borrow(), BTreeMap::from([(Card, F9)]));
        // It is gone again: taken with the next question, like any other.
        kga.back.borrow_mut().clear();
        s.set(want);
        assert!(s.refusals().is_empty());
    }

    #[test]
    fn nothing_is_left_behind() {
        let kga = Fake::default();
        // A killed predecessor's.
        kga.registered.borrow_mut().insert(Talk, F9);
        let mut s = HoldShortcuts::new(&kga);
        s.retry();
        assert!(kga.registered.borrow().is_empty());
        s.set(BTreeMap::from([(Dictate, F8), (Talk, F9)]));
        s.set(BTreeMap::from([(Dictate, F9)]));
        assert_eq!(*kga.registered.borrow(), BTreeMap::from([(Dictate, F9)]));
        // A failed removal is finished later.
        kga.down.set(true);
        s.set(BTreeMap::new());
        assert_eq!(kga.registered.borrow().len(), 1);
        kga.down.set(false);
        s.retry();
        assert!(kga.registered.borrow().is_empty());
        // Registered, but the answer was lost: not believed, then settled.
        kga.down.set(true);
        s.set(BTreeMap::from([(Dictate, F8)]));
        assert!(s.refusals().contains_key(&Dictate));
        kga.down.set(false);
        s.retry_at = None;
        s.retry();
        assert!(s.serves().0.contains_key(&Dictate));
        assert_eq!(*kga.registered.borrow(), BTreeMap::from([(Dictate, F8)]));
        // kglobalaccel came back empty.
        kga.registered.borrow_mut().clear();
        s.forget();
        s.retry();
        assert_eq!(kga.registered.borrow().len(), 1);
    }

    #[test]
    fn a_key_counts_only_when_it_is_the_one_that_is_registered() {
        let kga = Fake::default();
        let mut s = HoldShortcuts::new(&kga);
        s.set(BTreeMap::from([(Dictate, F8)]));
        // F8 is still taken, F9 is not.
        kga.down.set(true);
        s.set(BTreeMap::from([(Dictate, F9)]));
        assert!(s.refusals().contains_key(&Dictate));
        assert!(s.serves().0.is_empty());
        // Meanwhile somebody else took it: known with the retry.
        kga.down.set(false);
        let owner = "KWin: Present Windows".to_owned();
        kga.users.borrow_mut().insert(F9, owner.clone());
        s.retry();
        assert_eq!(s.refusals()[&Dictate].owner, Some(owner));
        assert!(kga.registered.borrow().is_empty());
        // kglobalaccel went away with a key that worked.
        s.set(BTreeMap::from([(Dictate, F8)]));
        assert!(s.refusals().is_empty());
        s.forget();
        assert!(s.refusals().contains_key(&Dictate));
        s.retry();
        assert!(s.refusals().is_empty());
    }

    #[test]
    fn lent_keys_come_back() {
        let kga = Fake::default();
        let mut s = HoldShortcuts::new(&kga);
        s.set(BTreeMap::from([(Dictate, F8)]));
        s.suspend(true).unwrap();
        assert!(kga.registered.borrow().is_empty());
        assert!(
            s.serves().0.contains_key(&Dictate),
            "it is still the role's"
        );
        // Looked at again meanwhile: they stay lent.
        s.set(BTreeMap::from([(Dictate, F8)]));
        assert!(kga.registered.borrow().is_empty() && s.refusals().is_empty());
        s.suspend(false).unwrap();
        assert_eq!(kga.registered.borrow().len(), 1);
        // Somebody else was faster.
        s.suspend(true).unwrap();
        kga.users.borrow_mut().insert(F8, "Some App: x".into());
        s.suspend(false).unwrap();
        assert_eq!(s.refusals()[&Dictate].code, Some(Code::Owned));
    }

    // --------------------------------------------------------------- holds

    /// Of Plasma 6.8.4.
    fn arbiter() -> Arbiter {
        arbiter_of(true)
    }

    fn arbiter_of(own_release: bool) -> Arbiter {
        let mut a = Arbiter::new(own_release);
        let combo = |k| Combo::from([k]);
        let roles = BTreeMap::from([(Dictate, combo(F8)), (Card, combo(F9))]);
        a.handle(In::Roles(Roles(roles)), Instant::now());
        a
    }

    /// KWin's defaults.
    const KEYBOARD: Option<Repetition> = Some(Repetition {
        delay: Duration::from_millis(600),
        period: Duration::from_millis(40),
    });

    /// Feed `(ms, message)` and collect `(ms, event)`, with a tick every 5 ms.
    fn play(a: &mut Arbiter, script: Vec<(u64, In)>) -> Vec<(u64, String)> {
        play_with(a, script, KEYBOARD, 0..0)
    }

    /// The same with another keyboard, and a KWin that hangs meanwhile.
    fn play_with(
        a: &mut Arbiter,
        mut script: Vec<(u64, In)>,
        repetition: Option<Repetition>,
        hangs: std::ops::Range<u64>,
    ) -> Vec<(u64, String)> {
        const LOOK: u64 = 700;
        let t0 = Instant::now();
        let time = |ms| t0 + Duration::from_millis(ms);
        let mut out = Vec::new();
        let end = script.iter().map(|(ms, _)| *ms).max().unwrap() + 5000;
        for ms in (0..=end).step_by(5) {
            let now = time(ms);
            let mut acts = Vec::new();
            while script.first().is_some_and(|(at, _)| *at <= ms) {
                acts.extend(a.handle(script.remove(0).1, now));
            }
            acts.extend(a.tick(now));
            for act in acts {
                out.push((
                    ms,
                    match act {
                        Act::Look(press, _) => {
                            // Awake for the whole look, or since it woke up.
                            let since = if hangs.contains(&ms) { hangs.end } else { ms };
                            let awake = Awake {
                                since: time(since),
                                repetition,
                            };
                            let at = since + LOOK;
                            let i = script.partition_point(|(t, _)| *t <= at);
                            script.insert(i, (at, In::Looked(press, Some(awake))));
                            continue;
                        }
                        Act::Down(on) => format!("taken {on}"),
                        Act::Say(v) if v["ev"] == "hold" => {
                            format!("{} {}", v["key"].as_str().unwrap(), v["down"])
                        }
                        Act::Say(v) => v["ev"].as_str().unwrap().to_owned(),
                    },
                ));
            }
        }
        out
    }

    fn list(l: &[(u64, &str)]) -> Vec<(u64, String)> {
        l.iter().map(|(m, s)| (*m, (*s).to_owned())).collect()
    }

    fn key(edge: Edge) -> In {
        In::Key(Dictate, edge)
    }

    /// Repeat signals as KWin sends them, from `from` until `to`.
    fn repeats(from: u64, to: u64) -> Vec<(u64, In)> {
        (from..to).step_by(45).map(|ms| (ms, key(Repeat))).collect()
    }

    fn script(parts: Vec<Vec<(u64, In)>>) -> Vec<(u64, In)> {
        let mut all: Vec<_> = parts.into_iter().flatten().collect();
        all.sort_by_key(|(ms, _)| *ms);
        all
    }

    fn watched(role: &str, down: bool) -> In {
        In::Watcher(json!({"ev": "hold", "key": role, "down": down}))
    }

    #[test]
    fn hold_and_tap() {
        let mut a = arbiter();
        let s = script(vec![
            vec![(0, key(Down)), (1500, key(Up))],
            repeats(600, 1500),
        ]);
        assert_eq!(
            play(&mut a, s),
            list(&[
                (0, "taken true"),
                (400, "dictate true"),
                (1520, "dictate false"),
                (1520, "taken false")
            ])
        );
        let tap = play(&mut a, vec![(0, key(Down)), (200, key(Up))]);
        assert_eq!(tap, list(&[(0, "taken true"), (220, "taken false")]));
        // Released before the delay, judged after it: still a tap.
        let tap = play(&mut a, vec![(0, key(Down)), (390, key(Up))]);
        assert_eq!(tap, list(&[(0, "taken true"), (410, "taken false")]));
    }

    /// Plasma 6.8.4: the release is the key's own, and a letter shows only in
    /// the silence of the repetition.
    #[test]
    fn a_letter_shows_in_the_silence() {
        let mut a = arbiter();
        let letter_at = |ms| {
            script(vec![
                vec![(0, key(Down)), (2000, key(Up))],
                repeats(600, ms),
            ])
        };
        let cancelled = list(&[
            (0, "taken true"),
            (400, "dictate true"),
            (2020, "stray"),
            (2020, "dictate false"),
            (2020, "taken false"),
        ]);
        assert_eq!(play(&mut a, letter_at(1000)), cancelled);
        // KWin was busy for a moment: no reason to lose a dictation.
        assert!(!play(&mut a, letter_at(1650)).iter().any(|e| e.1 == "stray"));
        // Up to Plasma 6.8.3 the letter ends the hold itself, and KWin was seen
        // being silent for longer than the limit.
        let mut old = arbiter_of(false);
        let lost = play(&mut old, letter_at(1524));
        assert_eq!(lost.last().unwrap().1, "taken false");
        assert!(!lost.iter().any(|e| e.1 == "stray"), "{lost:?}");
        // The user turned the repetition off.
        let s = vec![(0, key(Down)), (2000, key(Up))];
        assert!(!play(&mut a, s).iter().any(|e| e.1 == "stray"));
    }

    /// Up to Plasma 6.8.3 the release of any key ends the shortcut.
    #[test]
    fn typing_into_the_hold_key_does_not_lose_it() {
        let mut a = arbiter();
        let s = script(vec![
            vec![(0, key(Down)), (60, key(Up)), (1500, key(Up))],
            repeats(600, 1500),
        ]);
        assert_eq!(
            play(&mut a, s),
            list(&[
                (0, "taken true"),
                (80, "taken false"),
                (600, "taken true"),
                (600, "dictate true"),
                (1520, "dictate false"),
                (1520, "taken false")
            ])
        );
        // After a hold that ended nothing starts again by itself.
        let s = vec![(0, key(Down)), (900, key(Up)), (950, key(Repeat))];
        assert_eq!(play(&mut a, s).len(), 4);
    }

    /// The window with the keyboard inhibits global shortcuts: neither a repeat
    /// signal nor the release is reported any more.
    #[test]
    fn a_release_that_never_comes_closes_the_microphone() {
        for own_release in [true, false] {
            let mut a = arbiter_of(own_release);
            let into_window = |ms| {
                script(vec![
                    vec![(0, key(Down)), (ms + 20, In::Focus)],
                    repeats(600, ms),
                ])
            };
            // Judged 2.7 s after the last signal. The words count: the user went to
            // another window.
            let ended = |ms| {
                list(&[
                    (0, "taken true"),
                    (400, "dictate true"),
                    (ms, "dictate false"),
                    (ms, "taken false"),
                ])
            };
            assert_eq!(play(&mut a, into_window(1500)), ended(1455 + 2700));
            // Before the first repeat signal.
            assert_eq!(play(&mut a, into_window(500)), ended(2700));
            // No new window: it was a letter, or the like.
            let s = script(vec![vec![(0, key(Down))], repeats(600, 1500)]);
            let got = play(&mut a, s);
            assert_eq!(got[2], (1455 + 2700, "stray".to_owned()), "{got:?}");
            assert_eq!(got.len(), 5);
            // What comes after it is over changes nothing.
            let s = script(vec![
                vec![(0, key(Down)), (520, In::Focus), (9000, key(Up))],
                repeats(8000, 9000),
            ]);
            assert_eq!(play(&mut a, s), ended(2700));
            // The next hold works.
            let s = vec![(0, key(Down)), (900, key(Up))];
            assert_eq!(play(&mut a, s).len(), 4);
        }
    }

    /// Whether a silence was a letter does not depend on when the key comes up.
    #[test]
    fn a_window_that_comes_after_a_letter_does_not_save_the_hold() {
        let dropped = |focus: &[u64], up: Option<u64>| {
            let events = focus.iter().map(|ms| (*ms, In::Focus));
            let up = up.map(|ms| (ms, key(Up)));
            // The last signal comes at 1455 ms.
            let s = script(vec![
                vec![(0, key(Down))],
                repeats(600, 1500),
                events.chain(up).collect(),
            ]);
            let got = play(&mut arbiter(), s);
            assert_eq!(got.last().unwrap().1, "taken false");
            got.iter().any(|e| e.1 == "stray")
        };
        for focus in [2000, 3500, 4100] {
            assert!(dropped(&[focus], Some(focus + 50)), "released, {focus}");
            assert!(dropped(&[focus], None), "still down, {focus}");
        }
        // The window that took the keyboard, and what the user did afterwards.
        assert!(!dropped(&[1500, 3500], None));
        assert!(!dropped(&[1400, 1600, 3500], None));
        // The inhibitor can follow a little later. Much later, it was a letter.
        assert!(!dropped(&[1000], None));
        assert!(dropped(&[900], None));
        // Before the first signal the keyboard's delay counts.
        let early = |focus| {
            let s = vec![(0, key(Down)), (focus, In::Focus)];
            let got = play(&mut arbiter(), s);
            got.iter().any(|e| e.1 == "stray")
        };
        assert!(!early(600) && early(1500));
    }

    /// An end that is still in the pipe when the watcher is stopped.
    #[test]
    fn a_hold_of_the_watcher_ends_once() {
        let mut a = arbiter();
        let s = vec![
            (0, watched("talk", true)),
            (300, watched("talk", false)),
            (305, watched("talk", false)),
            (310, In::Watcher(json!({"ev": "stray"}))),
            (400, key(Down)),
            (1300, key(Up)),
        ];
        let got = play(&mut a, s);
        assert_eq!(got[..2], list(&[(0, "talk true"), (300, "talk false")]));
        assert_eq!(got.len(), 6, "{got:?}");
    }

    #[test]
    fn silence_alone_never_ends_a_hold() {
        let whole = |a: &mut Arbiter, s, keyboard, hangs| {
            let got = play_with(a, s, keyboard, hangs);
            let want = [
                (0, "taken true"),
                (400, "dictate true"),
                (20_020, "dictate false"),
                (20_020, "taken false"),
            ];
            assert_eq!(got, list(&want));
        };
        let held = || vec![(0, key(Down)), (1520, In::Focus), (20_000, key(Up))];
        let mut a = arbiter();
        // KDE does not repeat keys.
        whole(&mut a, held(), None, 0..0);
        // A layout in which this key does not repeat.
        let mut pause = arbiter();
        let roles = BTreeMap::from([(Dictate, Combo::from([HoldKey::Pause]))]);
        pause.handle(In::Roles(Roles(roles)), Instant::now());
        whole(&mut pause, held(), KEYBOARD, 0..0);
        // It does: from then on the silence counts from the start.
        let s = script(vec![
            vec![(0, key(Down)), (1000, key(Up))],
            repeats(600, 1000),
        ]);
        play(&mut pause, s);
        assert_eq!(
            play(&mut pause, vec![(0, key(Down))]).last().unwrap().0,
            2700
        );
        // KWin hangs for 8 s and goes on.
        let parts = vec![held(), repeats(600, 1500), repeats(9540, 20_000)];
        whole(&mut a, script(parts), KEYBOARD, 1500..9500);
        // The slowest keyboard that can be set: after 5 s, once a second.
        let slow = Some(Repetition {
            delay: Duration::from_secs(5),
            period: Duration::from_secs(1),
        });
        let ticks = (5..20).map(|s| (s * 1000, key(Repeat))).collect();
        whole(&mut a, script(vec![held(), ticks]), slow, 0..0);
        // Plasma 6.7 without repetition: the signals come at the delay.
        let ticks = (1..33).map(|n| (n * 600, key(Repeat))).collect();
        whole(&mut a, script(vec![held(), ticks]), None, 0..0);
    }

    #[test]
    fn kwin_is_awake_when_it_answers_in_time_and_often() {
        let keyboard = Repetition::new(25, 600);
        assert_eq!(keyboard, KEYBOARD);
        for off in [(0, 600), (0, 0), (25, 0), (-1, 600)] {
            assert_eq!(Repetition::new(off.0, off.1), None);
        }
        let start = Instant::now();
        let got = awake(None, || Ok(keyboard)).unwrap();
        assert!(got.since - start < ANSWER_EVERY && start.elapsed() >= ANSWER_EVERY * ANSWERS);
        // It hung during the third answer: only what follows counts.
        let mut n = 0;
        let got = awake(None, || {
            n += 1;
            if n == 3 {
                std::thread::sleep(ANSWER_FAST * 2);
            }
            Ok(keyboard)
        });
        assert!(got.unwrap().since - start > ANSWER_FAST * 2 + ANSWER_EVERY * (ANSWERS + 2));
        // Long enough for a slow repetition.
        let start = Instant::now();
        awake(Some(Duration::from_millis(400)), || Ok(None)).unwrap();
        assert!(start.elapsed() > Duration::from_millis(1200));
        assert_eq!(awake(None, || anyhow::bail!("gone")), None);
    }

    #[test]
    fn a_lost_release_does_not_keep_the_other_keys_dead() {
        // Nothing can be told from the silence: the limit ends it.
        let mut a = arbiter();
        let s = vec![
            (0, key(Down)),
            (130_000, watched("talk", true)),
            (130_500, watched("talk", false)),
        ];
        let want = list(&[
            (0, "taken true"),
            (400, "dictate true"),
            (125_400, "dictate false"),
            (125_400, "taken false"),
            (130_000, "talk true"),
            (130_500, "talk false"),
        ]);
        assert_eq!(play_with(&mut a, s, None, 0..0), want);
        // A press that was cancelled before its hold began, too.
        let s = vec![
            (0, key(Down)),
            (200, In::Other),
            (130_000, watched("talk", true)),
            (130_500, watched("talk", false)),
        ];
        let got = play_with(&mut a, s, None, 0..0);
        assert_eq!(got[1], (125_400, "taken false".to_owned()), "{got:?}");
        assert_eq!(got.len(), 4);
    }

    /// Up to Plasma 6.8.3 the other key's release looks like the end of the press.
    #[test]
    fn a_cancelled_press_does_not_start_again() {
        let mut a = arbiter_of(false);
        let s = script(vec![
            vec![
                (0, key(Down)),
                (200, In::Other),
                (280, key(Up)),
                (1500, key(Up)),
            ],
            repeats(600, 1500),
        ]);
        let got = play(&mut a, s);
        assert_eq!(got, list(&[(0, "taken true"), (300, "taken false")]));
    }

    #[test]
    fn a_lost_kglobalaccel_spoils_the_hold() {
        let s = vec![(0, key(Down)), (700, In::Lost)];
        let want = list(&[
            (0, "taken true"),
            (400, "dictate true"),
            (700, "stray"),
            (700, "dictate false"),
            (700, "taken false"),
        ]);
        assert_eq!(play(&mut arbiter(), s), want);
        // Not one of the watcher's.
        let s = vec![
            (0, watched("talk", true)),
            (300, In::Lost),
            (900, watched("talk", false)),
        ];
        assert_eq!(play(&mut arbiter(), s).len(), 2);
    }

    #[test]
    fn escape_ends_the_shortcut_first_and_cancels() {
        let mut a = arbiter();
        let cancelled = list(&[
            (0, "taken true"),
            (400, "dictate true"),
            (900, "stray"),
            (900, "dictate false"),
            (900, "taken false"),
        ]);
        for other in [In::Shortcut, In::Key(Card, Down)] {
            let s = vec![(0, key(Down)), (900, key(Up)), (900, other)];
            assert_eq!(play(&mut a, s), cancelled);
        }
        // Newer Plasma: the hold ends with its own key.
        let s = vec![
            (0, key(Down)),
            (900, In::Key(Card, Down)),
            (980, In::Key(Card, Up)),
            (1500, key(Up)),
        ];
        assert_eq!(
            play(&mut a, s),
            list(&[
                (0, "taken true"),
                (400, "dictate true"),
                (900, "stray"),
                (1520, "dictate false"),
                (1520, "taken false")
            ])
        );
    }

    #[test]
    fn two_sources_never_hold_at_once() {
        let mut a = arbiter();
        // F8 into a held modifier.
        let s = vec![
            (0, watched("talk", true)),
            (300, key(Down)),
            (400, In::Watcher(json!({"ev": "stray"}))),
            (900, key(Up)),
            (1000, watched("talk", false)),
        ];
        assert_eq!(
            play(&mut a, s),
            list(&[(0, "talk true"), (300, "stray"), (1000, "talk false")])
        );
        // A modifier into a held F8, seen at its press.
        let s = vec![(0, key(Down)), (700, In::Other), (1500, key(Up))];
        let want = list(&[
            (0, "taken true"),
            (400, "dictate true"),
            (700, "stray"),
            (1520, "dictate false"),
            (1520, "taken false"),
        ]);
        assert_eq!(play(&mut a, s), want);
        // The watcher had not heard of F8 yet: its hold is not passed on.
        let s = vec![
            (0, key(Down)),
            (700, watched("talk", true)),
            (800, In::Watcher(json!({"ev": "stray"}))),
            (900, watched("talk", false)),
            (1500, key(Up)),
        ];
        assert_eq!(play(&mut a, s), want);
        // Both work again afterwards.
        let s = vec![(0, watched("talk", true)), (500, watched("talk", false))];
        assert_eq!(play(&mut a, s).len(), 2);
        assert_eq!(play(&mut a, vec![(0, key(Down)), (900, key(Up))]).len(), 4);
    }

    #[test]
    fn lock_new_keys_and_a_lost_release_end_a_hold() {
        let mut a = arbiter();
        let ends = |end: In| {
            list(&[
                (0, "taken true"),
                (400, "dictate true"),
                (700, "dictate false"),
                (700, "taken false"),
            ]) == play(&mut arbiter(), vec![(0, key(Down)), (700, end)])
        };
        assert!(ends(In::Reset));
        assert!(ends(In::Roles(Roles::default())));
        assert!(ends(In::End));
        // The same roles again: it goes on.
        let same = In::Roles(a.roles.clone());
        let s = vec![(0, key(Down)), (700, same), (900, key(Up))];
        assert_eq!(play(&mut a, s)[2], (920, "dictate false".to_owned()));
        // Pressed again without a release in between.
        let s = vec![(0, key(Down)), (700, key(Down)), (900, key(Up))];
        let got: Vec<String> = play(&mut a, s).into_iter().map(|e| e.1).collect();
        assert_eq!(got.iter().filter(|e| *e == "dictate false").count(), 1);
        // A role that is not served here.
        assert!(play(&mut a, vec![(0, In::Key(Talk, Down))]).is_empty());
    }

    #[test]
    fn the_thread_says_the_last_word_before_it_ends() {
        let (tx, rx) = mpsc::channel();
        let mut h = Holds::start(true, |_| None, move |v| drop(tx.send(v))).unwrap();
        let (told, seen) = mpsc::channel();
        h.tx().send(In::Link(Box::new(move |on| {
            let _ = told.send(on);
        })));
        h.tx().send(In::Roles(Roles(BTreeMap::from([(
            Card,
            Combo::from([F9]),
        )]))));
        h.tx().send(In::Key(Card, Down));
        let v = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((&v["key"], &v["down"]), (&json!("card"), &json!(true)));
        h.stop();
        assert_eq!(rx.try_recv().unwrap()["down"], false);
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), [true, false]);
    }
}
