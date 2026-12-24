//! The hold keys: their names on the wire, which role a set of held keys means,
//! and the state machine that turns raw key edges into `hold` and `stray`
//! events. Pure: no compositor, no clock of its own.
//!
//! `x11-bridge` carries a copy of this file (`hold_watch/hold.rs`). Nothing in
//! here may depend on a compositor or on this crate, except `super::proto` for
//! [`Event`] and [`Role`].

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::proto::{Event, Role};

/// A key that can be held. The first three are the ones upstream offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HoldKey {
    RightControl,
    RightShift,
    RightOption,
    LeftControl,
    LeftShift,
    LeftOption,
    /// 1 to 24.
    F(u8),
    Pause,
    ScrollLock,
    Insert,
    Menu,
}

/// What a modifier key does to the next key, left or right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Modifier {
    Control,
    Shift,
    Option,
}

/// Keys a desktop treats alike (`caps.holdKeys.classes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    RightModifier,
    LeftModifier,
    ModifierPair,
    /// F1 to F12, Pause, Scroll Lock, Insert and Menu.
    Function,
    /// F13 to F24. Most keymaps call them something else.
    FunctionHigh,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::RightModifier => "right-modifier",
            Class::LeftModifier => "left-modifier",
            Class::ModifierPair => "modifier-pair",
            Class::Function => "function",
            Class::FunctionHigh => "function-high",
        }
    }

    /// Of keys that are held together.
    pub fn of(combo: &Combo) -> Self {
        match combo.first() {
            Some(_) if combo.len() > 1 => Class::ModifierPair,
            Some(key) => key.class(),
            None => Class::Function,
        }
    }
}

/// F1 to F24: label, wire name, XKB key code, key symbols. Keymaps give the high
/// ones the names of media keys.
#[rustfmt::skip]
const FUNCTION: [(&str, &str, u8, &[&str]); 24] = [
    ("F1", "f1", 67, &["F1"]),
    ("F2", "f2", 68, &["F2"]),
    ("F3", "f3", 69, &["F3"]),
    ("F4", "f4", 70, &["F4"]),
    ("F5", "f5", 71, &["F5"]),
    ("F6", "f6", 72, &["F6"]),
    ("F7", "f7", 73, &["F7"]),
    ("F8", "f8", 74, &["F8"]),
    ("F9", "f9", 75, &["F9"]),
    ("F10", "f10", 76, &["F10"]),
    ("F11", "f11", 95, &["F11"]),
    ("F12", "f12", 96, &["F12"]),
    ("F13", "f13", 191, &["F13", "XF86Tools"]),
    ("F14", "f14", 192, &["F14", "XF86Launch5"]),
    ("F15", "f15", 193, &["F15", "XF86Launch6"]),
    ("F16", "f16", 194, &["F16", "XF86Launch7"]),
    ("F17", "f17", 195, &["F17", "XF86Launch8"]),
    ("F18", "f18", 196, &["F18", "XF86Launch9"]),
    ("F19", "f19", 197, &["F19"]),
    ("F20", "f20", 198, &["F20", "XF86AudioMicMute"]),
    ("F21", "f21", 199, &["F21", "XF86TouchpadToggle"]),
    ("F22", "f22", 200, &["F22", "XF86TouchpadOn"]),
    ("F23", "f23", 201, &["F23", "XF86TouchpadOff"]),
    ("F24", "f24", 202, &["F24"]),
];

impl HoldKey {
    pub const MODIFIERS: [HoldKey; 6] = [
        HoldKey::RightControl,
        HoldKey::RightShift,
        HoldKey::RightOption,
        HoldKey::LeftControl,
        HoldKey::LeftShift,
        HoldKey::LeftOption,
    ];

    /// Every key there is.
    pub fn all() -> impl Iterator<Item = HoldKey> {
        Self::MODIFIERS
            .into_iter()
            .chain((1..=24).map(HoldKey::F))
            .chain([
                HoldKey::Pause,
                HoldKey::ScrollLock,
                HoldKey::Insert,
                HoldKey::Menu,
            ])
    }

    fn row(self) -> (&'static str, &'static str, u8, &'static [&'static str]) {
        match self {
            HoldKey::RightControl => ("Right Ctrl", "right-control", 105, &["Control_R"]),
            HoldKey::RightShift => ("Right Shift", "right-shift", 62, &["Shift_R"]),
            HoldKey::RightOption => (
                "Right Alt",
                "right-option",
                108,
                &["Alt_R", "ISO_Level3_Shift"],
            ),
            HoldKey::LeftControl => ("Left Ctrl", "left-control", 37, &["Control_L"]),
            HoldKey::LeftShift => ("Left Shift", "left-shift", 50, &["Shift_L"]),
            HoldKey::LeftOption => ("Left Alt", "left-option", 64, &["Alt_L"]),
            HoldKey::F(n) => FUNCTION[usize::from(n.clamp(1, 24)) - 1],
            HoldKey::Pause => ("Pause", "pause", 127, &["Pause"]),
            HoldKey::ScrollLock => ("Scroll Lock", "scroll-lock", 78, &["Scroll_Lock"]),
            HoldKey::Insert => ("Insert", "insert", 118, &["Insert"]),
            HoldKey::Menu => ("Menu", "menu", 135, &["Menu"]),
        }
    }

    /// What users call the key.
    pub fn label(self) -> &'static str {
        self.row().0
    }

    /// Its name in requests.
    pub fn name(self) -> &'static str {
        self.row().1
    }

    /// XKB key code (evdev + 8). The physical key, whatever the layout puts
    /// on it: Right Alt is `ISO_Level3_Shift` on most non-US layouts.
    pub fn code(self) -> u8 {
        self.row().2
    }

    /// Key names a user's own binding of this key can use.
    pub fn keysyms(self) -> &'static [&'static str] {
        self.row().3
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::all().find(|k| k.name() == name)
    }

    pub fn from_code(code: u8) -> Option<Self> {
        Self::all().find(|k| k.code() == code)
    }

    pub fn modifier(self) -> Option<Modifier> {
        match self {
            HoldKey::RightControl | HoldKey::LeftControl => Some(Modifier::Control),
            HoldKey::RightShift | HoldKey::LeftShift => Some(Modifier::Shift),
            HoldKey::RightOption | HoldKey::LeftOption => Some(Modifier::Option),
            _ => None,
        }
    }

    /// A key that is no modifier does something in the application at every
    /// press, so it has to be taken away from it.
    pub fn is_modifier(self) -> bool {
        self.modifier().is_some()
    }

    pub fn class(self) -> Class {
        match self {
            HoldKey::RightControl | HoldKey::RightShift | HoldKey::RightOption => {
                Class::RightModifier
            }
            HoldKey::LeftControl | HoldKey::LeftShift | HoldKey::LeftOption => Class::LeftModifier,
            HoldKey::F(13..) => Class::FunctionHigh,
            _ => Class::Function,
        }
    }
}

/// Keys held together: one, or two modifiers.
pub type Combo = BTreeSet<HoldKey>;

/// `Right Ctrl`, `Right Ctrl + Right Shift`.
pub fn label(combo: &Combo) -> String {
    let all: Vec<&str> = combo.iter().map(|k| k.label()).collect();
    all.join(" + ")
}

/// `f8`, `right-control+right-shift`, `off` (`None`). `Err`: a reason for users.
pub fn parse_combo(name: &str) -> Result<Option<Combo>, String> {
    if name == "off" || name.is_empty() {
        return Ok(None);
    }
    let keys: Vec<Option<HoldKey>> = name.split('+').map(HoldKey::parse).collect();
    match keys[..] {
        [Some(key)] => Ok(Some(Combo::from([key]))),
        [None] => Err(format!("unknown key {name:?}")),
        [Some(a), Some(b)] if a.is_modifier() && b.is_modifier() => {
            if a.modifier() == b.modifier() {
                return Err(
                    "use two different keys, for example Right Ctrl and Right Shift".into(),
                );
            }
            Ok(Some(Combo::from([a, b])))
        }
        _ => Err("a hold key is one key, or two modifier keys".into()),
    }
}

/// Which keys mean which role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roles(pub BTreeMap<Role, Combo>);

impl Roles {
    pub fn role_of(&self, held: &Combo) -> Option<Role> {
        self.0.iter().find(|(_, c)| *c == held).map(|(r, _)| *r)
    }

    /// Every key that takes part in a role.
    pub fn keys(&self) -> BTreeSet<HoldKey> {
        self.0.values().flatten().copied().collect()
    }

    /// Every two-key role as `(held first, pressed second)`, both orders.
    pub fn pairs(&self) -> Vec<(HoldKey, HoldKey)> {
        let mut out = Vec::new();
        for c in self.0.values() {
            let k: Vec<HoldKey> = c.iter().copied().collect();
            if let [a, b] = k[..] {
                out.extend([(a, b), (b, a)]);
            }
        }
        out
    }
}

/// Measured on X11: shorter presses are no event at all.
pub fn delay(role: Role) -> Duration {
    match role {
        Role::Dictate => Duration::from_millis(400),
        Role::Talk | Role::Card => Duration::from_millis(250),
    }
}

/// How long a first key without a role of its own waits for the second one. Its
/// release can go unreported when a letter follows (Right Shift for a capital).
pub const PAIR_WAIT: Duration = Duration::from_millis(1000);

/// No hold is longer, whatever got lost: an open microphone must end. Upstream
/// stops listening after 120 s.
pub const MAX_HOLD: Duration = Duration::from_secs(125);

/// A key edge as a compositor can report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    /// `key` went down; `with`: another hold key, or just its modifier, was
    /// already down. The modifier alone does not tell left from right, so this
    /// only counts when a hold key with that modifier was seen going down first.
    Press { key: HoldKey, with: Option<HoldKey> },
    /// One of the held keys went up (with two held: the first of them).
    Release,
    /// Any other key went down while hold keys are down.
    Stray,
}

/// What the caller must do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Do {
    Emit(Event),
    /// Watch every other key while exactly these are held (replaces an
    /// earlier `Watch`).
    Watch(Combo),
    Unwatch,
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Idle,
    /// Down, not long enough yet. At `until` the role starts; without a role
    /// (these keys alone mean nothing, a second one may) the wait is over.
    Pending {
        held: Combo,
        role: Option<Role>,
        until: Instant,
    },
    /// Ends at `until` at the latest.
    Active {
        held: Combo,
        role: Role,
        until: Instant,
    },
    /// Still held after another key; only its end is left to report.
    Spoiled {
        held: Combo,
        role: Role,
        until: Instant,
    },
}

#[derive(Debug)]
pub struct HoldMachine {
    roles: Roles,
    state: State,
    release_after_stray: bool,
}

impl HoldMachine {
    /// `release_after_stray`: the compositor still reports the release of a
    /// hold key after another key went down (as upstream sees it on X11).
    /// Otherwise the hold's end follows the stray at once.
    pub fn new(release_after_stray: bool) -> Self {
        Self {
            roles: Roles::default(),
            state: State::Idle,
            release_after_stray,
        }
    }

    /// New key assignment. A running hold ends.
    pub fn set_roles(&mut self, roles: Roles) -> Vec<Do> {
        if roles == self.roles {
            return Vec::new();
        }
        self.roles = roles;
        self.reset()
    }

    /// The key state is lost (compositor reload, key set changed): end a
    /// running hold rather than leave it down for ever.
    pub fn reset(&mut self) -> Vec<Do> {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Idle => Vec::new(),
            State::Pending { .. } => vec![Do::Unwatch],
            State::Active { role, .. } => vec![Do::Emit(up(role)), Do::Unwatch],
            // Unwatched since the stray.
            State::Spoiled { role, .. } => vec![Do::Emit(up(role))],
        }
    }

    /// The other keys cannot be watched, so the end of this hold could be
    /// missed: do not start it. A running hold ends.
    pub fn cancel(&mut self) -> Vec<Do> {
        self.reset()
    }

    /// When [`Self::tick`] has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        match self.state {
            State::Idle => None,
            State::Pending { until, .. }
            | State::Active { until, .. }
            | State::Spoiled { until, .. } => Some(until),
        }
    }

    /// Is a hold on, also one that another key has spoiled?
    pub fn in_hold(&self) -> bool {
        matches!(self.state, State::Active { .. } | State::Spoiled { .. })
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, State::Active { .. })
    }

    pub fn tick(&mut self, now: Instant) -> Vec<Do> {
        if self.deadline().is_none_or(|at| now < at) {
            return Vec::new();
        }
        match &self.state {
            State::Pending {
                held,
                role: Some(role),
                ..
            } => {
                let (held, role) = (held.clone(), *role);
                self.state = State::Active {
                    held,
                    role,
                    until: now + MAX_HOLD,
                };
                vec![Do::Emit(Event::Hold {
                    key: role,
                    down: true,
                })]
            }
            _ => self.reset(),
        }
    }

    pub fn event(&mut self, ev: KeyEvent, now: Instant) -> Vec<Do> {
        // A deadline that passed before this event was read counts first.
        let mut out = self.tick(now);
        match ev {
            KeyEvent::Release => out.extend(self.reset()),
            KeyEvent::Stray => out.extend(self.stray()),
            // Keys that are no modifiers never pair. Their release does not get
            // lost either, so the hold is still on.
            KeyEvent::Press { key, with } if self.is_foreign(key, with) => {
                out.extend(self.stray());
            }
            KeyEvent::Press { key, with: None } => {
                // Its release was never reported: that hold is over.
                out.extend(self.reset());
                out.extend(self.begin(Combo::from([key]), now));
            }
            KeyEvent::Press {
                key,
                with: Some(first),
            } => match &self.state {
                State::Pending { held, .. } if is_alone(held, first) => {
                    let both = held.iter().copied().chain([key]).collect();
                    out.extend(self.begin(both, now));
                }
                // A second hold key into a running hold is just another key.
                State::Active { .. } => out.extend(self.stray()),
                // The left modifier, or a hold that already ended.
                _ => {}
            },
        }
        out
    }

    /// Is `key` one that can only be "another key" for the running hold?
    fn is_foreign(&self, key: HoldKey, with: Option<HoldKey>) -> bool {
        let held = match &self.state {
            State::Idle => return false,
            State::Pending { held, .. }
            | State::Active { held, .. }
            | State::Spoiled { held, .. } => held,
        };
        let plain = |k: &HoldKey| !k.is_modifier();
        !held.contains(&key) && (held.iter().any(plain) || with.is_some() && plain(&key))
    }

    fn begin(&mut self, held: Combo, now: Instant) -> Vec<Do> {
        let role = self.roles.role_of(&held);
        let out = match role {
            Some(_) => vec![Do::Watch(held.clone())],
            // Nothing can start from these keys alone, so nothing to watch.
            None => vec![Do::Unwatch],
        };
        let until = now + role.map_or(PAIR_WAIT, delay);
        self.state = State::Pending { held, role, until };
        out
    }

    /// Another key: a pending hold never happened, a running one is spoiled.
    fn stray(&mut self) -> Vec<Do> {
        match &self.state {
            State::Active { held, role, until } if self.release_after_stray => {
                let (held, role, until) = (held.clone(), *role, *until);
                self.state = State::Spoiled { held, role, until };
                vec![Do::Emit(Event::Stray), Do::Unwatch]
            }
            State::Active { .. } => {
                let mut out = vec![Do::Emit(Event::Stray)];
                out.extend(self.reset());
                out
            }
            State::Spoiled { .. } => Vec::new(),
            State::Idle | State::Pending { .. } => self.reset(),
        }
    }
}

/// Is `held` one key, namely `key` or the other key with its modifier?
fn is_alone(held: &Combo, key: HoldKey) -> bool {
    held.len() == 1
        && held
            .iter()
            .all(|h| *h == key || h.is_modifier() && h.modifier() == key.modifier())
}

fn up(role: Role) -> Event {
    Event::Hold {
        key: role,
        down: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HoldKey::{
        F, LeftControl, LeftShift, RightControl as Control, RightOption as Opt, RightShift as Shift,
    };

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .filter_map(|(r, n)| Some((*r, parse_combo(n).unwrap()?)))
                .collect(),
        )
    }

    fn machine() -> HoldMachine {
        machine_with(false)
    }

    fn machine_with(release_after_stray: bool) -> HoldMachine {
        let mut m = HoldMachine::new(release_after_stray);
        m.set_roles(roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
            (Role::Card, "right-option"),
        ]));
        m
    }

    fn press(key: HoldKey) -> KeyEvent {
        KeyEvent::Press { key, with: None }
    }

    fn press_with(first: HoldKey, key: HoldKey) -> KeyEvent {
        KeyEvent::Press {
            key,
            with: Some(first),
        }
    }

    /// The protocol events only.
    fn emitted(d: Vec<Do>) -> Vec<Event> {
        d.into_iter()
            .filter_map(|d| match d {
                Do::Emit(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    fn hold(key: Role, down: bool) -> Event {
        Event::Hold { key, down }
    }

    #[test]
    fn names_map_to_physical_keys() {
        assert_eq!(parse_combo("off"), Ok(None));
        assert_eq!(
            parse_combo("right-control+right-shift"),
            Ok(Some(Combo::from([Control, Shift])))
        );
        assert!(parse_combo("right-shift+right-shift").is_err());
        assert!(parse_combo("right-shift+right-control+right-option").is_err());
        assert_eq!(
            HoldKey::MODIFIERS.map(HoldKey::code),
            [105, 62, 108, 37, 50, 64],
            "Control_R, Shift_R, Right Alt, Control_L, Shift_L, Alt_L"
        );
        assert_eq!(HoldKey::from_code(62), Some(Shift));
        assert_eq!(HoldKey::from_code(74), Some(F(8)));
        assert_eq!(HoldKey::from_code(38), None, "A");
    }

    #[test]
    fn delays_per_role() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        for (key, role, wait) in [(Control, Role::Dictate, 400), (Opt, Role::Card, 250)] {
            let mut m = machine();
            assert_eq!(m.event(press(key), t), vec![Do::Watch(Combo::from([key]))]);
            assert_eq!(m.deadline(), Some(t + ms(wait)));
            assert!(m.tick(t + ms(wait - 1)).is_empty());
            assert_eq!(emitted(m.tick(t + ms(wait))), vec![hold(role, true)]);
            assert!(m.tick(t + ms(5000)).is_empty(), "only once");
            assert_eq!(
                emitted(m.event(KeyEvent::Release, t + ms(5001))),
                vec![hold(role, false)]
            );
        }
    }

    #[test]
    fn a_tap_is_no_event() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(
            m.event(KeyEvent::Release, t + Duration::from_millis(390)),
            vec![Do::Unwatch]
        );
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn combination_in_both_orders() {
        let ms = Duration::from_millis;
        for (first, second) in [(Control, Shift), (Shift, Control)] {
            let t = Instant::now();
            let mut m = machine();
            m.event(press(first), t);
            let d = m.event(press_with(first, second), t + ms(100));
            assert_eq!(d, vec![Do::Watch(Combo::from([Control, Shift]))]);
            // The talk delay counts from the second key; dictate never starts.
            assert!(m.tick(t + ms(349)).is_empty());
            assert_eq!(emitted(m.tick(t + ms(350))), vec![hold(Role::Talk, true)]);
            assert_eq!(
                emitted(m.event(KeyEvent::Release, t + ms(900))),
                vec![hold(Role::Talk, false)]
            );
        }
    }

    #[test]
    fn the_left_modifier_starts_nothing() {
        let t = Instant::now();
        let mut m = machine();
        // Left Ctrl held, then Right Shift: same modifier, no right-key press.
        assert!(m.event(press_with(Control, Shift), t).is_empty());
        assert_eq!(m.deadline(), None);
        assert!(m.event(KeyEvent::Release, t).is_empty());
    }

    #[test]
    fn a_key_without_its_own_role_is_not_watched() {
        let t = Instant::now();
        let mut m = machine();
        assert_eq!(m.event(press(Shift), t), vec![Do::Unwatch]);
        assert!(emitted(m.tick(t + Duration::from_secs(5))).is_empty());
    }

    #[test]
    fn stray_before_the_delay_cancels_silently() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        let d = m.event(KeyEvent::Stray, t + Duration::from_millis(50));
        assert!(emitted(d).is_empty());
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
        // The combination cannot start from the spoiled press either.
        assert!(
            m.event(press_with(Control, Shift), t + Duration::from_secs(1))
                .is_empty()
        );
    }

    #[test]
    fn stray_during_a_hold_ends_it() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            m.event(KeyEvent::Stray, t + s * 2),
            vec![
                Do::Emit(Event::Stray),
                Do::Emit(hold(Role::Dictate, false)),
                Do::Unwatch
            ]
        );
        // The late release (when a compositor does report it) adds nothing.
        assert!(emitted(m.event(KeyEvent::Release, t + s * 3)).is_empty());
        // A second hold key into a running hold is a stray too.
        m.event(press(Control), t + s * 4);
        m.tick(t + s * 5);
        assert_eq!(
            emitted(m.event(press_with(Control, Shift), t + s * 6)),
            vec![Event::Stray, hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn the_real_release_after_a_stray() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine_with(true);
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            m.event(KeyEvent::Stray, t + s * 2),
            vec![Do::Emit(Event::Stray), Do::Unwatch]
        );
        assert!(!m.is_active());
        assert!(m.event(KeyEvent::Stray, t + s * 3).is_empty(), "once");
        let more = m.event(press_with(Control, Shift), t + s * 3);
        assert!(more.is_empty(), "no new hold from a spoiled one");
        assert_eq!(
            m.event(KeyEvent::Release, t + s * 4),
            vec![Do::Emit(hold(Role::Dictate, false))]
        );
        // A tap spoiled before its delay stays silent.
        m.event(press(Control), t + s * 5);
        let quick = t + s * 5 + Duration::from_millis(50);
        assert!(emitted(m.event(KeyEvent::Stray, quick)).is_empty());
        assert!(emitted(m.event(KeyEvent::Release, quick)).is_empty());
        // The lock screen or a reload ends a spoiled hold too.
        m.event(press(Control), t + s * 6);
        m.tick(t + s * 7);
        m.event(KeyEvent::Stray, t + s * 8);
        assert_eq!(emitted(m.reset()), vec![hold(Role::Dictate, false)]);
    }

    #[test]
    fn a_lost_release_heals_on_the_next_press() {
        let t = Instant::now();
        let s = Duration::from_secs(1);
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + s);
        assert_eq!(
            emitted(m.event(press(Control), t + s * 2)),
            vec![hold(Role::Dictate, false)]
        );
        assert_eq!(emitted(m.tick(t + s * 3)), vec![hold(Role::Dictate, true)]);
    }

    #[test]
    fn a_late_event_does_not_lose_the_hold() {
        // The release is read long after the deadline passed (busy process):
        // both edges are still reported.
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(
            emitted(m.event(KeyEvent::Release, t + Duration::from_secs(2))),
            vec![hold(Role::Dictate, true), hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn new_roles_end_a_running_hold() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        m.tick(t + Duration::from_secs(1));
        let same = m.roles.clone();
        assert!(
            m.set_roles(same).is_empty(),
            "unchanged keys change nothing"
        );
        assert!(m.is_active());
        assert_eq!(
            emitted(m.set_roles(Roles::default())),
            vec![hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn a_first_key_does_not_wait_for_ever() {
        // Right Shift for a capital letter: its release goes unreported. Much
        // later Left Shift + Right Ctrl looks like the pair.
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Shift), t);
        m.tick(t + PAIR_WAIT);
        let later = t + Duration::from_secs(3);
        assert!(m.event(press_with(Shift, Control), later).is_empty());
        assert_eq!(m.deadline(), None);
        // Also when no tick came in between.
        m.event(press(Shift), t);
        assert!(emitted(m.event(press_with(Shift, Control), later)).is_empty());
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn every_hold_ends() {
        let t = Instant::now();
        for spoil in [false, true] {
            let mut m = machine_with(true);
            m.event(press(Control), t);
            let on = t + Duration::from_millis(400);
            m.tick(on);
            if spoil {
                m.event(KeyEvent::Stray, on);
            }
            assert_eq!(m.deadline(), Some(on + MAX_HOLD));
            assert_eq!(
                emitted(m.tick(on + MAX_HOLD)),
                vec![hold(Role::Dictate, false)]
            );
            assert_eq!(m.deadline(), None);
        }
    }

    #[test]
    fn cancelled_before_it_starts() {
        let t = Instant::now();
        let mut m = machine();
        m.event(press(Control), t);
        assert_eq!(m.cancel(), vec![Do::Unwatch]);
        assert!(m.tick(t + Duration::from_secs(1)).is_empty());
    }

    #[test]
    fn pairs_and_keys() {
        let r = machine().roles;
        assert_eq!(r.keys(), BTreeSet::from([Control, Shift, Opt]));
        assert_eq!(r.pairs(), vec![(Control, Shift), (Shift, Control)]);
    }

    #[test]
    fn every_key_has_its_own_name_and_code() {
        let all: Vec<HoldKey> = HoldKey::all().collect();
        assert_eq!(all.len(), 6 + 24 + 4);
        let codes: BTreeSet<u8> = all.iter().map(|k| k.code()).collect();
        assert_eq!(codes.len(), all.len());
        for k in all {
            assert_eq!(HoldKey::parse(k.name()), Some(k));
            assert_eq!(parse_combo(k.name()), Ok(Some(Combo::from([k]))));
            assert!(!k.keysyms().is_empty() && !k.label().is_empty());
        }
        assert_eq!(F(8).label(), "F8");
        assert_eq!((F(1).code(), F(10).code()), (67, 76));
        assert_eq!((F(13).code(), F(24).code()), (191, 202));
    }

    #[test]
    fn classes() {
        let of = |n: &str| Class::of(&parse_combo(n).unwrap().unwrap()).as_str();
        for (name, class) in [
            ("right-option", "right-modifier"),
            ("left-shift", "left-modifier"),
            ("left-control+right-shift", "modifier-pair"),
            ("f8", "function"),
            ("f12", "function"),
            ("menu", "function"),
            ("scroll-lock", "function"),
            ("f13", "function-high"),
            ("f24", "function-high"),
        ] {
            assert_eq!(of(name), class, "{name}");
        }
    }

    #[test]
    fn names_that_cannot_be_held() {
        for (name, why) in [
            ("space", "unknown key \"space\""),
            ("f25", "unknown key"),
            ("f0", "unknown key"),
            ("F8", "unknown key"),
            ("ctrl+alt+d", "one key, or two modifier keys"),
            ("f8+f9", "one key, or two modifier keys"),
            ("right-control+f8", "one key, or two modifier keys"),
            ("left-control+right-control", "two different keys"),
        ] {
            let e = parse_combo(name).unwrap_err();
            assert!(e.contains(why), "{name}: {e}");
        }
    }

    fn own(list: &[(Role, &str)]) -> HoldMachine {
        let mut m = HoldMachine::new(true);
        m.set_roles(roles(list));
        m
    }

    #[test]
    fn a_function_key_is_held_like_a_modifier() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut m = own(&[(Role::Dictate, "f8"), (Role::Card, "f9")]);
        assert_eq!(
            m.event(press(F(8)), t),
            vec![Do::Watch(Combo::from([F(8)]))]
        );
        assert_eq!(m.event(KeyEvent::Release, t + ms(200)), vec![Do::Unwatch]);
        m.event(press(F(8)), t);
        assert_eq!(
            emitted(m.tick(t + ms(400))),
            vec![hold(Role::Dictate, true)]
        );
        assert_eq!(
            emitted(m.event(KeyEvent::Release, t + ms(900))),
            vec![hold(Role::Dictate, false)]
        );
    }

    #[test]
    fn another_hold_key_into_a_function_key_is_another_key() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        // With and without the compositor knowing what else is down.
        for with in [None, Some(F(8))] {
            let mut m = own(&[(Role::Dictate, "f8"), (Role::Talk, "right-control")]);
            let other = KeyEvent::Press { key: Control, with };
            m.event(press(F(8)), t);
            m.tick(t + ms(400));
            assert_eq!(emitted(m.event(other, t + ms(500))), vec![Event::Stray]);
            assert!(
                m.tick(t + ms(5000)).is_empty(),
                "the second one never starts"
            );
            assert_eq!(
                emitted(m.event(KeyEvent::Release, t + ms(5001))),
                vec![hold(Role::Dictate, false)]
            );
            // Before the delay: nothing happened at all.
            m.event(press(F(8)), t + ms(6000));
            assert!(emitted(m.event(other, t + ms(6050))).is_empty());
            assert!(m.tick(t + ms(9000)).is_empty());
        }
        // A function key into a modifier.
        let mut m = own(&[(Role::Dictate, "right-control"), (Role::Card, "f8")]);
        m.event(press(Control), t);
        m.tick(t + ms(400));
        let d = m.event(press_with(Control, F(8)), t + ms(500));
        assert_eq!(emitted(d), vec![Event::Stray]);
    }

    #[test]
    fn left_keys_and_mixed_pairs() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut m = own(&[
            (Role::Dictate, "left-control"),
            (Role::Talk, "left-control+right-shift"),
        ]);
        // A compositor that only knows "Ctrl is down" names the right key.
        for first in [LeftControl, Control] {
            m.event(press(LeftControl), t);
            m.event(press_with(first, Shift), t + ms(50));
            assert_eq!(emitted(m.tick(t + ms(300))), vec![hold(Role::Talk, true)]);
            m.event(KeyEvent::Release, t + ms(400));
        }
        // Another Shift is not that pair.
        m.event(press(LeftControl), t);
        m.event(press_with(LeftControl, LeftShift), t + ms(50));
        assert!(m.tick(t + ms(900)).is_empty());
    }
}
