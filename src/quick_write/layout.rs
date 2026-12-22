//! Which keys paste right now.
//!
//! The portal presses keys by position. Position 47 is V on a US keyboard but K
//! on Dvorak, where Ctrl+K deletes a line. So on a Latin layout nothing is
//! guessed: without a V no key is pressed. A layout without Latin letters
//! (Russian, Greek) has none by nature. Apps then look at the user's other
//! layouts, and so does this. When every layout is of that kind, Ctrl plus any of
//! the 33 letter keys pastes nothing in GTK 3 and KWrite (tried with a Russian
//! layout alone, Plasma 6.7.2). Shift+Insert does there, in Firefox and in
//! Electron too, and it is the clipboard that it pastes, not the selection.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use wayland_client::protocol::{wl_keyboard, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

use super::conn::Conn;

/// Keysym numbers, for keymaps that spell symbols as numbers.
/// The right one where the left one does something else (`grp:lctrl_toggle`
/// switches the layout with it).
const CONTROL: [(&str, u32); 2] = [("Control_L", 0xffe3), ("Control_R", 0xffe4)];
const SHIFT: [(&str, u32); 2] = [("Shift_L", 0xffe1), ("Shift_R", 0xffe2)];
const INSERT: (&str, u32) = ("Insert", 0xff63);
/// XKB key codes are evdev codes plus 8.
const XKB_OFFSET: i32 = 8;
const MAX_KEYMAP: u32 = 4 << 20;
const LAYOUT_TIMEOUT: Duration = Duration::from_millis(300);
/// The whole lookup.
const LIMIT: Duration = Duration::from_millis(700);

/// Two keys that paste together, as evdev codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub modifier: i32,
    pub key: i32,
}

/// The keys to press on the active layout. `Err`: there is none, or
/// the layout could not be read, and then no key may be pressed at all.
pub fn paste_keys() -> Result<Chord> {
    super::with_deadline(LIMIT, || Some(find(keymap(), active_layout)))
        .unwrap_or_else(|| Err(anyhow!("the desktop did not answer in time")))
}

fn find(keymap: Result<String>, active: impl FnOnce() -> Result<usize>) -> Result<Chord> {
    let keymap = keymap.context("the keyboard layout is unknown")?;
    let map = Keymap::parse(&keymap).ok_or_else(|| anyhow!("the keyboard layout is unknown"))?;
    // One layout: nothing to ask for.
    let active = if map.layouts == 1 { Ok(0) } else { active() };
    match active {
        Ok(n) if n < map.layouts => map.pick(n).ok_or_else(|| {
            anyhow!("the active keyboard layout has no keys that paste for certain")
        }),
        // Harmless when it makes no difference.
        unknown => {
            let first = map.pick(0);
            let same = (1..map.layouts).all(|n| map.pick(n) == first);
            first.filter(|_| same).ok_or_else(|| {
                let why = unknown
                    .err()
                    .map(|e| format!(" ({e:#})"))
                    .unwrap_or_default();
                anyhow!("which keyboard layout is active is unknown{why}")
            })
        }
    }
}

/// Index of the active layout. Without KWin's service the answer is
/// unknown, not "the first".
fn active_layout() -> Result<usize> {
    let conn = crate::abort_watch::connect_bounded().map_err(|e| anyhow!("{e}"))?;
    let proxy = conn.with_proxy("org.kde.keyboard", "/Layouts", LAYOUT_TIMEOUT);
    let (n,): (u32,) = proxy.method_call("org.kde.KeyboardLayouts", "getLayout", ())?;
    Ok(n as usize)
}

// ------------------------------------------------------------ keymap text

/// The symbols of a key without and with Shift.
type Levels<'a> = (&'a str, &'a str);

struct Key<'a> {
    /// `None`: the key has no known code.
    evdev: Option<i32>,
    /// Per layout of this key; never empty.
    groups: Vec<Levels<'a>>,
}

impl<'a> Key<'a> {
    /// XKB: a key with fewer layouts than the keymap starts over.
    fn on(&self, layout: usize) -> Levels<'a> {
        self.groups[layout % self.groups.len()]
    }
}

struct Keymap<'a> {
    keys: Vec<Key<'a>>,
    /// Number of layouts, at least 1.
    layouts: usize,
}

impl<'a> Keymap<'a> {
    /// `None`: this is no keymap that can be understood.
    fn parse(keymap: &'a str) -> Option<Self> {
        let codes = key_codes(keymap);
        let symbols = &keymap[keymap.find("xkb_symbols")?..];
        let mut keys = Vec::new();
        for part in symbols.split("key <").skip(1) {
            let Some((name, rest)) = part.split_once('>') else {
                continue;
            };
            let body = rest.split("};").next().unwrap_or(rest);
            let mut groups = Vec::new();
            for (group, levels) in key_symbols(body) {
                if groups.len() <= group {
                    groups.resize(group + 1, ("", ""));
                }
                groups[group] = levels;
            }
            if !groups.is_empty() {
                let evdev = codes.get(name.trim()).map(|c| c - XKB_OFFSET);
                keys.push(Key { evdev, groups });
            }
        }
        let layouts = keys.iter().map(|k| k.groups.len()).max()?;
        (!codes.is_empty()).then_some(Self { keys, layouts })
    }

    /// The key that is V on this layout. Also one that has the capital first,
    /// but not one where V needs Shift: Ctrl would meet the other symbol.
    fn v_on(&self, layout: usize) -> Option<i32> {
        let is_v = |(plain, shifted): Levels| {
            is_symbol(plain, 'v') || (is_symbol(plain, 'V') && is_symbol(shifted, 'v'))
        };
        let mut keys = self.keys.iter().filter(|k| is_v(k.on(layout)));
        keys.find_map(|k| k.evdev)
    }

    /// Certainly a layout without Latin letters: not one whose symbols are
    /// spelled in a way that is not known here.
    fn is_non_latin(&self, layout: usize) -> bool {
        self.keys.iter().all(|k| {
            let symbol = k.on(layout).0;
            let latin = ('a'..='z').chain('A'..='Z').any(|c| is_symbol(symbol, c));
            is_known_spelling(symbol) && !latin
        })
    }

    /// A key without letters, wherever the user has it (Ctrl and Caps Lock can
    /// be swapped).
    fn named(&self, layout: usize, (name, keysym): (&str, u32)) -> Option<i32> {
        let is_it = |k: &&Key| {
            let symbol = k.on(layout).0;
            symbol == name || number(symbol) == Some(keysym)
        };
        self.keys.iter().filter(is_it).find_map(|k| k.evdev)
    }

    /// The keys to press while this layout is active.
    fn pick(&self, active: usize) -> Option<Chord> {
        let with = |modifier: [(&str, u32); 2], key| {
            let mut sides = modifier.into_iter();
            let modifier = sides.find_map(|m| self.named(active, m))?;
            Some(Chord { modifier, key })
        };
        if let Some(key) = self.v_on(active) {
            return with(CONTROL, key);
        }
        if !self.is_non_latin(active) {
            return None;
        }
        let mut others = (0..self.layouts).filter_map(|n| self.v_on(n));
        match others.next() {
            Some(key) if others.all(|k| k == key) => with(CONTROL, key),
            Some(_) => None,
            // Not next to a Latin layout whose V was not found: apps would
            // take that layout's letter at this position.
            None if (0..self.layouts).all(|n| self.is_non_latin(n)) => {
                with(SHIFT, self.named(active, INSERT)?)
            }
            None => None,
        }
    }
}

/// A keysym's name, a digit, or a number as `0x..`. (`U0076` is like a name.)
fn is_known_spelling(token: &str) -> bool {
    let word = token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let number = token.starts_with(|c: char| c.is_ascii_digit());
    word && (!number || token.len() == 1 || token.starts_with("0x") || token.starts_with("0X"))
}

/// Is a keymap's symbol the ASCII letter `wanted`? Written as its name (`v`),
/// as a keysym number (`0x76`, which newer libxkbcommon hands out) or as a
/// character (`U0076`). `V` is another symbol than `v`.
fn is_symbol(token: &str, wanted: char) -> bool {
    /// Keysyms of characters without an old number of their own.
    const UNICODE: u32 = 0x0100_0000;
    let mut name = [0; 4];
    if token == wanted.encode_utf8(&mut name) {
        return true;
    }
    let wanted = u32::from(wanted);
    number(token).is_some_and(|n| n == wanted || n == UNICODE + wanted)
        || token.strip_prefix('U').and_then(hex) == Some(wanted)
}

fn hex(digits: &str) -> Option<u32> {
    u32::from_str_radix(digits, 16).ok()
}

/// `0x76`.
fn number(token: &str) -> Option<u32> {
    let digits = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"));
    digits.and_then(hex)
}

/// `<AB04> = 55;` lines of the `xkb_keycodes` section.
fn key_codes(keymap: &str) -> HashMap<&str, i32> {
    let section = keymap.split("xkb_types").next().unwrap_or(keymap);
    section
        .split(';')
        .filter_map(|line| {
            let (name, code) = line.rsplit_once('=')?;
            let name = name.rsplit_once('<')?.1.split_once('>')?.0;
            Some((name, code.trim().parse().ok()?))
        })
        .collect()
}

/// The symbols of every layout of one key: `[ v, V ]`, or
/// `symbols[1]= [ v, V ], symbols[2]= [ ... ]` (also `symbols[Group1]`).
fn key_symbols(body: &str) -> Vec<(usize, Levels<'_>)> {
    fn levels(list: &str) -> Option<Levels<'_>> {
        let mut symbols = list[..list.find(']')?].split(',').map(str::trim);
        Some((symbols.next()?, symbols.next().unwrap_or("")))
    }
    if !body.contains("symbols[") {
        // `type= "..."` may come first; lists follow each other per layout.
        let lists = body.split('[').skip(1);
        return lists
            .enumerate()
            .filter_map(|(n, list)| Some((n, levels(list)?)))
            .collect();
    }
    body.split("symbols[")
        .skip(1)
        .filter_map(|part| {
            let (group, rest) = part.split_once(']')?;
            let n: usize = group.trim().trim_start_matches("Group").parse().ok()?;
            Some((n.checked_sub(1)?, levels(&rest[rest.find('[')? + 1..])?))
        })
        .collect()
}

// ---------------------------------------------------------------- Wayland

#[derive(Default)]
struct State(Option<(OwnedFd, u32)>);

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
        {
            state.0 = Some((fd, size));
        }
    }
}
wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);

/// The compositor's keymap: every client gets it, also without focus.
fn keymap() -> Result<String> {
    let conn = Conn::connect()?;
    let mut queue = conn.conn.new_event_queue::<State>();
    let qh = queue.handle();
    let seat = conn.bind_seat(&qh)?;
    let _keyboard = seat.get_keyboard(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state).context("keymap roundtrip")?;
    let (fd, size) = state.0.ok_or_else(|| anyhow!("no keymap"))?;
    let mut text = vec![0u8; size.min(MAX_KEYMAP) as usize];
    File::from(fd)
        .read_exact_at(&mut text, 0)
        .context("reading the keymap")?;
    while text.last() == Some(&0) {
        text.pop();
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
	minimum = 8;
	maximum = 708;
	<AC05>               = 42;
	<AB04>               = 55;
	<AB09>               = 60;
	<LCTL> = 37; <CAPS> = 66; <LFSH> = 50; <RTSH> = 62; <RCTL> = 105; <INS> = 118;
	indicator 1 = "Caps Lock";
	alias <X>            = <AB04>;
};
xkb_types "(unnamed)" { type "ALPHABETIC" { modifiers= Shift+Lock; }; };
xkb_symbols "(unnamed)" {
	name[1]="English";
"#;

    fn map(keys: &str) -> String {
        with_modifiers(keys, "Control_L", "Caps_Lock")
    }

    fn with_modifiers(keys: &str, lctl: &str, caps: &str) -> String {
        format!(
            "{HEAD}{keys}key <LCTL> {{ [ {lctl} ] }};\nkey <CAPS> {{ [ {caps} ] }};\n\
             key <LFSH> {{ [ Shift_L ] }};\nkey <INS> {{ [ 0xff63 ] }};\n}};\n}};\n"
        )
    }

    const DVORAK: &str =
        "key <AB04> { type= \"ALPHABETIC\", [ k, K ] };\nkey <AB09> { [ v, V ] };\n";
    const US_DVORAK: &str = "key <AB04> { symbols[Group1]= [ v, V ], symbols[Group2]= [ k, K ] };\n\
         key <AB09> { symbols[Group1]= [ period, greater ], symbols[Group2]= [ v, V ] };\n";

    const SHIFT_INSERT: i32 = -1;

    fn never() -> Result<usize> {
        panic!("not asked with one layout")
    }

    /// The key that goes with Ctrl; [`SHIFT_INSERT`] for the other chord.
    fn code(keys: &str, active: impl FnOnce() -> Result<usize>) -> Option<i32> {
        match find(Ok(map(keys)), active).ok()? {
            Chord { modifier: 29, key } => Some(key),
            Chord {
                modifier: 42,
                key: 110,
            } => Some(SHIFT_INSERT),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_layout() {
        let us = "\tkey <AB04>               {\t[               v,               V ] };\n";
        assert_eq!(code(us, never), Some(47));
        // Dvorak: V is where the US keyboard has the full stop.
        assert_eq!(code(DVORAK, never), Some(52));
    }

    /// Newer libxkbcommon writes keysym numbers instead of names.
    #[test]
    fn symbols_as_numbers_and_characters() {
        assert_eq!(code("key <AB04> {\t[ 0x76, 0x56 ] };\n", never), Some(47));
        assert_eq!(code("key <AB04> {\t[ U0076, U0056 ] };\n", never), Some(47));
        let dvorak = "key <AB04> {\t[ 0x6b, 0x4b ] };\nkey <AB09> {\t[ 0x76, 0x56 ] };\n";
        assert_eq!(code(dvorak, never), Some(52));
        let two = "key <AB04> { symbols[1]= [ 0x76, 0x56 ], symbols[2]= [ 0x6b, 0x4b ] };\n\
             key <AB09> { symbols[1]= [ 0x2e, 0x3e ], symbols[2]= [ 0x76, 0x56 ] };\n";
        assert_eq!(code(two, || Ok(0)), Some(47));
        assert_eq!(code(two, || Ok(1)), Some(52));
        // Russian in numbers: no V anywhere.
        let ru = "key <AB04> { [ 0x6cd, 0x6ed ] };\n";
        assert_eq!(code(ru, never), Some(SHIFT_INSERT));
    }

    #[test]
    fn only_the_small_letter_counts() {
        for v in ["v", "0x76", "0x0076", "0X76", "0x1000076", "U0076", "U76"] {
            assert!(is_symbol(v, 'v'), "{v}");
        }
        for other in [
            "V", "0x56", "U0056", "vertical", "0x", "U", "0x760", "118", "",
        ] {
            assert!(!is_symbol(other, 'v'), "{other}");
        }
        // The capital first is the same key; V only with Shift is not.
        assert_eq!(code("key <AB09> { [ 0x56, 0x76 ] };\n", never), Some(52));
        assert_eq!(code("key <AB04> { [ k, v ] };\n", never), None);
    }

    #[test]
    fn several_layouts() {
        assert_eq!(code(US_DVORAK, || Ok(0)), Some(47));
        assert_eq!(code(US_DVORAK, || Ok(1)), Some(52));
        assert_eq!(code(US_DVORAK, || Ok(7)), None, "more than the keymap has");
        // A key with one layout is the same on all of them.
        let same = "key <AB04> { [ v, V ] };\n\
             key <AB09> { symbols[1]= [ period ], symbols[2]= [ colon ] };\n";
        assert_eq!(code(same, || Ok(1)), Some(47));
    }

    const RU: &str = "key <AB04> { [ Cyrillic_em, Cyrillic_EM ] };\n\
         key <AB09> { [ Cyrillic_yu, Cyrillic_YU ] };\nkey <AE01> { [ 1, exclam ] };\n";
    const US_RU: &str = "key <AB04> { symbols[1]= [ v, V ], symbols[2]= [ Cyrillic_em, Cyrillic_EM ] };\n\
         key <AB09> { symbols[1]= [ period, greater ], symbols[2]= [ Cyrillic_yu, Cyrillic_YU ] };\n";
    const DVORAK_RU: &str = "key <AB04> { symbols[1]= [ k, K ], symbols[2]= [ 0x6cd, 0x6ed ] };\n\
         key <AB09> { symbols[1]= [ v, V ], symbols[2]= [ 0x6c0, 0x6e0 ] };\n";
    const US_DVORAK_RU: &str = "key <AB04> { symbols[1]= [ v, V ], symbols[2]= [ k, K ], symbols[3]= [ Cyrillic_em ] };\n\
         key <AB09> { symbols[1]= [ period ], symbols[2]= [ v, V ], symbols[3]= [ Cyrillic_yu ] };\n";

    #[test]
    fn a_non_latin_layout_uses_the_v_of_the_others() {
        assert_eq!(code(US_RU, || Ok(1)), Some(47));
        assert_eq!(code(DVORAK_RU, || Ok(1)), Some(52));
        assert_eq!(code(US_DVORAK_RU, || Ok(2)), None, "they disagree");
        assert_eq!(code(US_DVORAK_RU, || Ok(1)), Some(52), "Dvorak has its own");
    }

    #[test]
    fn a_non_latin_layout_alone_uses_shift_insert() {
        assert_eq!(code(RU, never), Some(SHIFT_INSERT));
        let ru_gr = "key <AB04> { symbols[1]= [ Cyrillic_em ], symbols[2]= [ Greek_omega ] };\n";
        assert_eq!(code(ru_gr, || Ok(1)), Some(SHIFT_INSERT));
    }

    #[test]
    fn a_latin_layout_whose_v_is_not_found_spoils_the_way_out() {
        let odd = "key <AB04> { symbols[1]= [ k, K ], symbols[2]= [ Cyrillic_em ] };\n\
             key <AB09> { symbols[1]= [ <118> ], symbols[2]= [ Cyrillic_yu ] };\n";
        assert_eq!(code(odd, || Ok(1)), None);
    }

    /// The next unknown spelling of a Dvorak "v" must not end in Ctrl+K.
    #[test]
    fn a_latin_layout_without_v_presses_nothing() {
        for keys in [
            "key <AB04> { [ k, K ] };\nkey <AB09> { [ <118>, <86> ] };\n",
            // Not one letter is understood: not proof of a non-Latin layout.
            "key <AB04> { [ <107>, <75> ] };\nkey <AB09> { [ <118>, <86> ] };\n",
            "key <AB04> { [ 107, 75 ] };\nkey <AB09> { [ 118, 86 ] };\n",
        ] {
            let e = find(Ok(map(keys)), never).unwrap_err();
            assert!(e.to_string().contains("no keys that paste"), "{e:#}");
        }
        let us = "key <AB04> { symbols[1]= [ v, V ], symbols[2]= [ k, K ] };\n";
        assert_eq!(code(us, || Ok(1)), None, "not the V of another layout");
    }

    #[test]
    fn an_unknown_active_layout_is_fine_when_all_have_the_same_key() {
        let absent = || Err(anyhow!("no such service"));
        assert_eq!(code(US_RU, absent), Some(47));
        assert_eq!(code(DVORAK_RU, absent), Some(52));
        assert_eq!(code(US_DVORAK, absent), None);
        assert_eq!(code(US_DVORAK_RU, absent), None);
        assert_eq!(code(US_RU, || Ok(9)), Some(47), "no such layout");
        let half = "key <AB04> { symbols[1]= [ v, V ], symbols[2]= [ k, K ] };\n";
        assert_eq!(code(half, absent), None, "one has none");
    }

    #[test]
    fn nothing_is_guessed() {
        assert!(find(Err(anyhow!("no answer")), || Ok(0)).is_err());
        assert!(find(Ok(String::new()), || Ok(0)).is_err());
        assert!(find(Ok("xkb_symbols {}".into()), || Ok(0)).is_err());
        // Two layouts, and which one is active is not known: Ctrl+K on one.
        assert!(code(US_DVORAK, || Err(anyhow!("timeout"))).is_none());
    }

    #[test]
    fn ctrl_is_where_the_user_has_it() {
        let us = "key <AB04> { [ v, V ] };\n";
        let swapped = with_modifiers(us, "Caps_Lock", "0xffe3");
        let chord = find(Ok(swapped), never).unwrap();
        assert_eq!((chord.modifier, chord.key), (58, 47), "not Caps Lock + V");
        assert!(find(Ok(with_modifiers(us, "a", "b")), never).is_err());
        // `grp:lctrl_toggle`: the left key switches the layout.
        let right = "key <RCTL> { [ Control_R ] };\n";
        let toggle = with_modifiers(&format!("{us}{right}"), "ISO_Next_Group", "Caps_Lock");
        let chord = find(Ok(toggle), never).unwrap();
        assert_eq!((chord.modifier, chord.key), (97, 47));
        // Both there: the left one.
        assert_eq!(code(&format!("{right}{us}"), never), Some(47));
        // The same with Shift, where Shift+Insert is needed.
        let ru = "key <AB04> { [ Cyrillic_em ] };\nkey <RTSH> { [ 0xffe2 ] };\n";
        let toggle = map(ru).replace("[ Shift_L ]", "[ ISO_Next_Group ]");
        let chord = find(Ok(toggle), never).unwrap();
        assert_eq!((chord.modifier, chord.key), (54, 110));
    }
}
