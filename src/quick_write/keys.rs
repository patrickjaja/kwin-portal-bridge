//! The hold keys: `x11-bridge hold-watch` on the session's XWayland, kept
//! alive and fed with the wanted keys, and whether KWin forwards the keys to
//! XWayland at all (the user's setting, never changed here).

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::hold_keys::{read, split};
use super::proto::Role;

/// The app waits 2 s for an answer to `set-keys`, a start included.
const ANSWER: Duration = Duration::from_millis(600);
/// Restarts in a row before giving up; a run longer than [`HEALTHY`] resets it.
const MAX_RESTARTS: u32 = 5;
const HEALTHY: Duration = Duration::from_secs(60);
const EXIT_WAIT: Duration = Duration::from_millis(500);
const SLOW_START: Duration = Duration::from_secs(10);

// ---------------------------------------------------------- KWin's setting

/// `kwinrc` `[Xwayland] XwaylandEavesdrops`: which keys X11 apps get to see
/// while a Wayland app has the keyboard ("Legacy X11 App Support").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eavesdrops {
    None,
    Modifiers,
    /// Modifiers, and other keys while Ctrl, Alt or Meta is held. The default.
    Combinations,
    All,
}

impl Eavesdrops {
    /// The way KConfig reads a choice: its name in any case, else its number.
    fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "none" | "0" => Self::None,
            "modifiers" | "1" => Self::Modifiers,
            "combinations" | "2" => Self::Combinations,
            "all" | "3" => Self::All,
            _ => return None,
        })
    }

    /// The files KWin reads, most important first.
    fn files() -> Vec<PathBuf> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let home = var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|h| Path::new(&h).join(".config")));
        let system = var("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
        home.into_iter()
            .chain(
                system
                    .split(':')
                    .filter(|d| !d.is_empty())
                    .map(PathBuf::from),
            )
            .map(|d| d.join("kwinrc"))
            .collect()
    }

    pub fn current() -> Self {
        let texts: Vec<String> = Self::files()
            .iter()
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .collect();
        Self::from_files(&texts)
    }

    /// `texts`: most important first. A less important file wins only when it
    /// locks the key (`[$i]`).
    fn from_files(texts: &[String]) -> Self {
        let mut value = None;
        for text in texts.iter().rev() {
            if let Some((v, locked)) = lookup(text, "Xwayland", "XwaylandEavesdrops") {
                value = Some(v);
                if locked {
                    break;
                }
            }
        }
        value
            .as_deref()
            .and_then(Self::parse)
            .unwrap_or(Self::Combinations)
    }
}

/// One key of a KConfig file: the value, and whether it is locked for users
/// (the key, its group or the whole file carry `[$i]`).
fn lookup(text: &str, group: &str, key: &str) -> Option<(String, bool)> {
    let (mut here, mut group_locked, mut file_locked) = (false, false, false);
    let mut found = None;
    let mut before_groups = true;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            if before_groups && line == "[$i]" {
                file_locked = true;
                continue;
            }
            before_groups = false;
            let (name, locked) = match line.strip_suffix("[$i]") {
                Some(n) => (n, true),
                None => (line, false),
            };
            here = name == format!("[{group}]");
            group_locked = locked;
            continue;
        }
        if !here || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (name, options) = k.trim().split_once('[').unwrap_or((k.trim(), ""));
        if name == key {
            let locked = file_locked || group_locked || options.contains("$i");
            // `[$d]`: the key was deleted.
            found = (!options.contains("$d")).then(|| (v.trim().to_owned(), locked));
        }
    }
    found
}

// ------------------------------------------------------------------ child

/// What the watcher reports.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyMsg {
    /// A `hold` or `stray` line, passed on as it is.
    Event(Value),
    Error(String),
    /// Another key went down while a key of ours was taken ([`Watcher::taken`]).
    Other,
    /// The watcher started to work, gave up, or answered about its keys when no
    /// request waited for it.
    Changed,
}

type Sink = Arc<dyn Fn(KeyMsg) + Send + Sync>;

/// The three key names of `set-keys`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub talk: String,
    pub card: String,
    pub dictate: String,
}

impl Keys {
    fn off() -> Self {
        let off = || "off".to_owned();
        Self {
            talk: off(),
            card: off(),
            dictate: off(),
        }
    }

    pub fn roles(&self) -> [(Role, &str); 3] {
        [
            (Role::Dictate, &self.dictate),
            (Role::Talk, &self.talk),
            (Role::Card, &self.card),
        ]
    }

    /// The other roles off.
    pub fn only(&self, keep: impl Fn(Role) -> bool) -> Self {
        let kept = |role, name: &String| {
            if keep(role) {
                name.clone()
            } else {
                "off".into()
            }
        };
        Self {
            talk: kept(Role::Talk, &self.talk),
            card: kept(Role::Card, &self.card),
            dictate: kept(Role::Dictate, &self.dictate),
        }
    }

    /// Does the watcher have to serve a role, or would it once it has a key?
    pub fn want_modifier(&self) -> bool {
        let (taken, watched) = split(&read(self.roles()));
        !watched.is_empty() || taken.is_empty()
    }
}

#[derive(Default)]
struct State {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// The last `set-keys` that was asked for.
    keys: Option<Keys>,
    /// Role of a hold that was reported and not ended.
    holding: Option<String>,
    answer: Option<(u64, Sender<Value>)>,
    /// When it was asked for, and what the watcher said to it.
    asked: Option<Instant>,
    result: Option<Value>,
    next_id: u64,
    /// Why there is no watcher, in plain words.
    down: Option<String>,
    /// Started then, and its first line has not come yet.
    starting: Option<Instant>,
    stopping: bool,
    /// Wanted again after `stopping`: the supervisor starts a new one.
    again: bool,
    /// A thread is looking after the watcher.
    supervised: bool,
    /// The screen is locked: no keys are watched.
    locked: bool,
    /// Nor while a new key is recorded.
    lent: bool,
    /// A hold key that KDE took for Quick write is down.
    taken: bool,
}

pub struct Watcher {
    state: Arc<Mutex<State>>,
    path: PathBuf,
    sink: Sink,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|p| p.into_inner())
}

fn set_keys_line(id: u64, k: &Keys) -> String {
    json!({"id": id, "op": "set-keys", "talk": k.talk, "card": k.card, "dictate": k.dictate})
        .to_string()
}

impl State {
    fn write(&mut self, line: &str) -> bool {
        self.stdin
            .as_mut()
            .is_some_and(|s| writeln!(s, "{line}").and_then(|()| s.flush()).is_ok())
    }

    /// Send the keys that count right now.
    fn apply(&mut self) -> Option<mpsc::Receiver<Value>> {
        let keys = match (&self.keys, self.paused()) {
            (Some(k), false) => k.clone(),
            _ => Keys::off(),
        };
        self.next_id += 1;
        let id = self.next_id;
        let (tx, rx) = mpsc::channel();
        self.answer = Some((id, tx));
        self.asked = Some(Instant::now());
        self.result = None;
        self.write(&set_keys_line(id, &keys)).then_some(rx)
    }

    fn paused(&self) -> bool {
        self.locked || self.lent
    }

    /// It should have said something by now: XWayland starts on demand and can
    /// take a while, but not this long.
    fn is_stuck(&self) -> bool {
        self.starting.is_some_and(|t| t.elapsed() > SLOW_START)
    }

    fn why_down(&self) -> Option<String> {
        if self.is_stuck() {
            return Some("the key watcher does not start".into());
        }
        self.starting.is_none().then(|| self.down.clone()).flatten()
    }

    fn tell_taken(&mut self) {
        self.write(&json!({"op": "taken", "on": self.taken}).to_string());
    }

    /// The watcher is gone: its hold is spoiled and ends now.
    fn end_hold(&mut self) -> Vec<Value> {
        let Some(role) = self.holding.take() else {
            return Vec::new();
        };
        vec![
            json!({"ev": "stray"}),
            json!({"ev": "hold", "key": role, "down": false}),
        ]
    }
}

impl Watcher {
    pub fn new(path: PathBuf, sink: Sink) -> Self {
        let state = State {
            down: Some("the key watcher is not running".into()),
            ..State::default()
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            path,
            sink,
        }
    }

    #[cfg(test)]
    fn running(&self) -> bool {
        lock(&self.state).down.is_none()
    }

    /// `None`: it works, or is just starting (XWayland starts on demand and
    /// can take a while).
    pub fn why_down(&self) -> Option<String> {
        lock(&self.state).why_down()
    }

    /// Start it if it is not running; waits up to `wait` for its first line.
    pub fn start(&self, wait: Duration) {
        let spawn = {
            let mut s = lock(&self.state);
            if s.supervised && s.stopping {
                // Stopped a moment ago: the supervisor goes on instead of
                // ending. It looks at this under the same lock.
                s.stopping = false;
                s.again = true;
                s.starting = Some(Instant::now());
            }
            let spawn = !s.supervised;
            if spawn {
                s.supervised = true;
                s.stopping = false;
                s.starting = Some(Instant::now());
            }
            spawn
        };
        if spawn {
            let (state, path, sink) = (self.state.clone(), self.path.clone(), self.sink.clone());
            let spawned = std::thread::Builder::new()
                .name("hold-watch".into())
                .spawn(move || supervise(&state, &path, &sink));
            if spawned.is_err() {
                let mut s = lock(&self.state);
                s.supervised = false;
                s.starting = None;
                return;
            }
        }
        let until = Instant::now() + wait;
        while lock(&self.state).starting.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Assign the keys: the `set-keys` result.
    pub fn set_keys(&self, keys: Keys) -> Value {
        let rx = {
            let mut s = lock(&self.state);
            s.keys = Some(keys.clone());
            let later = s.starting.is_some() || s.paused();
            s.apply().filter(|_| !later)
        };
        if let Some(v) = rx.and_then(|rx| rx.recv_timeout(ANSWER).ok()) {
            return v;
        }
        self.current(&keys)
    }

    /// The `set-keys` result as of now, for the keys that were assigned last.
    /// Whenever it can have changed without a request, [`KeyMsg::Changed`] says so.
    pub fn current(&self, keys: &Keys) -> Value {
        let s = lock(&self.state);
        if let Some(why) = s.why_down() {
            return refuse_all(keys, &why);
        }
        let later = s.starting.is_some() || s.paused();
        match &s.result {
            // It gets them with its first line, or when the screen is unlocked.
            _ if later => bind_all(keys),
            Some(v) => v.clone(),
            None if s.asked.is_some_and(|t| t.elapsed() < ANSWER) => bind_all(keys),
            None => refuse_all(keys, "the key watcher did not answer"),
        }
    }

    /// While the screen is locked no hold may start, and the release of a key
    /// that is held now would never be seen.
    pub fn lock(&self, locked: bool) {
        self.pause(|s| s.locked = locked);
    }

    /// A new key is being recorded: none may start a hold meanwhile.
    pub fn lend(&self, lent: bool) {
        self.pause(|s| s.lent = lent);
    }

    fn pause(&self, change: impl FnOnce(&mut State)) {
        let mut s = lock(&self.state);
        let before = s.paused();
        change(&mut s);
        if s.paused() != before {
            s.apply();
        }
    }

    /// Tells the watcher that a key of ours is down which it cannot see: it
    /// starts no hold then and reports every other key.
    pub fn taken(&self) -> impl Fn(bool) + Send + use<> {
        let state = self.state.clone();
        move |on| {
            let mut s = lock(&state);
            s.taken = on;
            s.tell_taken();
        }
    }

    /// End it (stdin EOF, then a kill).
    pub fn stop(&self) {
        let child = {
            let mut s = lock(&self.state);
            s.stopping = true;
            s.again = false;
            s.starting = None;
            s.stdin = None;
            s.down = Some("the key watcher is not running".into());
            // Under the lock, like every line of a hold: its end must not
            // overtake its begin.
            for e in s.end_hold() {
                (self.sink)(KeyMsg::Event(e));
            }
            s.child.take()
        };
        if let Some(mut c) = child {
            let until = Instant::now() + EXIT_WAIT;
            while matches!(c.try_wait(), Ok(None)) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// No way out leaves the program running.
impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `set-keys` without a watcher: every key refused for the same reason.
pub fn refuse_all(keys: &Keys, why: &str) -> Value {
    let refused: serde_json::Map<String, Value> = keys
        .roles()
        .into_iter()
        .filter(|(_, k)| !matches!(*k, "" | "off"))
        .map(|(role, _)| (role.as_str().to_owned(), json!(why)))
        .collect();
    json!({"bound": [], "refused": refused})
}

fn bind_all(keys: &Keys) -> Value {
    let roles = keys.roles().into_iter();
    let bound: Vec<&str> = roles
        .filter(|(_, k)| !matches!(*k, "" | "off"))
        .map(|(role, _)| role.as_str())
        .collect();
    json!({"bound": bound, "refused": {}})
}

/// Run the watcher until it is stopped, starting it again when it dies.
fn supervise(state: &Mutex<State>, path: &Path, sink: &Sink) {
    let mut failures = 0;
    loop {
        let started = Instant::now();
        let why = run_once(state, path, sink);
        let (went_on, ended) = {
            let mut s = lock(state);
            s.stdin = None;
            if let Some(mut c) = s.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            for e in s.end_hold() {
                sink(KeyMsg::Event(e));
            }
            // Decided under the lock: `start` either sees this thread go on, or
            // sees that it is gone.
            let went_on = std::mem::take(&mut s.again);
            if s.stopping {
                s.supervised = false;
            } else if !went_on {
                s.starting = None;
                s.down = Some(why.clone());
            }
            (went_on, s.stopping)
        };
        if ended {
            return;
        }
        if went_on {
            failures = 0;
            continue;
        }
        sink(KeyMsg::Changed);
        if started.elapsed() > HEALTHY {
            failures = 0;
        }
        failures += 1;
        let give_up = failures > MAX_RESTARTS;
        sink(KeyMsg::Error(if give_up {
            format!("the key watcher ended and is not started again: {why}")
        } else {
            format!("the key watcher ended: {why}")
        }));
        let until = Instant::now() + Duration::from_millis(250 << failures);
        loop {
            {
                let mut s = lock(state);
                if s.stopping || give_up {
                    s.supervised = false;
                    return;
                }
                if std::mem::take(&mut s.again) {
                    failures = 0;
                    break;
                }
            }
            if Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// One life of the watcher; returns why it ended.
fn run_once(state: &Mutex<State>, path: &Path, sink: &Sink) -> String {
    let spawned = Command::new(path)
        .arg("hold-watch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return format!("it cannot be started: {e}"),
    };
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    {
        let mut s = lock(state);
        if s.stopping {
            let _ = child.kill();
            let _ = child.wait();
            return "stopped".into();
        }
        s.child = Some(child);
        s.stdin = stdin;
    }
    let Some(stdout) = stdout else {
        return "no output".into();
    };
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["ev"].as_str() {
            Some("ready") => {
                let mut s = lock(state);
                s.down = None;
                s.apply();
                if s.taken {
                    s.tell_taken();
                }
                // Last: `start` waits for it.
                s.starting = None;
                drop(s);
                sink(KeyMsg::Changed);
            }
            Some("unavailable") => {
                return v["reason"].as_str().unwrap_or("no reason").to_owned();
            }
            Some("hold") => {
                let mut s = lock(state);
                s.holding = v["down"]
                    .as_bool()
                    .unwrap_or(false)
                    .then(|| v["key"].as_str().unwrap_or("").to_owned());
                sink(KeyMsg::Event(v));
            }
            Some("stray") => sink(KeyMsg::Event(v)),
            Some("other") => sink(KeyMsg::Other),
            Some("error") => sink(KeyMsg::Error(
                v["msg"].as_str().unwrap_or("unknown").to_owned(),
            )),
            _ => {
                let mut s = lock(state);
                if let Some((id, tx)) = s.answer.take() {
                    if v["id"] == json!(id) {
                        s.result = Some(v["result"].clone());
                        drop(s);
                        if tx.send(v["result"].clone()).is_err() {
                            // Nobody waits for it: after a start, an unlock, or
                            // too late.
                            sink(KeyMsg::Changed);
                        }
                    } else {
                        s.answer = Some((id, tx));
                    }
                }
            }
        }
    }
    "its output ended".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(files: &[&str]) -> Eavesdrops {
        Eavesdrops::from_files(&files.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn kwins_setting() {
        use Eavesdrops::*;
        assert_eq!(mode(&[]), Combinations);
        assert_eq!(mode(&["[Xwayland]\nScale=1\n"]), Combinations);
        let user = "[Desktops]\nXwaylandEavesdrops=All\n[Xwayland]\nXwaylandEavesdrops=None\n";
        assert_eq!(mode(&[user]), None);
        assert_eq!(
            mode(&["[Xwayland]\nXwaylandEavesdrops=modifiers"]),
            Modifiers
        );
        assert_eq!(mode(&["[Xwayland]\nXwaylandEavesdrops=3"]), All);
        assert_eq!(mode(&["[Xwayland]\nXwaylandEavesdrops=?"]), Combinations);
        // The user's file wins over the system's, unless that one is locked.
        let system = "[Xwayland]\nXwaylandEavesdrops=All\n";
        assert_eq!(mode(&[user, system]), None);
        assert_eq!(mode(&["", system]), All);
        for locked in [
            "[Xwayland]\nXwaylandEavesdrops[$i]=All\n",
            "[Xwayland][$i]\nXwaylandEavesdrops=All\n",
            "[$i]\n[Xwayland]\nXwaylandEavesdrops=All\n",
        ] {
            assert_eq!(mode(&[user, locked]), All, "{locked}");
        }
        assert_eq!(
            mode(&["[Xwayland]\nXwaylandEavesdrops[$d]\n", ""]),
            Combinations
        );
        // A subgroup is another group.
        assert_eq!(
            mode(&["[Xwayland][x]\nXwaylandEavesdrops=None\n"]),
            Combinations
        );
    }

    #[test]
    fn refusals_name_only_the_keys_in_use() {
        let keys = Keys {
            talk: "right-control+right-shift".into(),
            card: "off".into(),
            dictate: "right-control".into(),
        };
        assert_eq!(
            refuse_all(&keys, "why"),
            json!({"bound": [], "refused": {"talk": "why", "dictate": "why"}})
        );
    }

    /// A stand-in watcher: a shell script.
    fn fake(name: &str, body: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("kpb-qw-{name}-{}", std::process::id()));
        write_program(&p, body);
        p
    }

    /// By another process: a descriptor of this one, open for writing, would be
    /// inherited by whatever another test starts in that moment, and the program
    /// could not be run ("Text file busy").
    fn write_program(path: &Path, body: &str) {
        let script = r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 700 "$1""#;
        let done = Command::new("sh")
            .args(["-c", script, "sh"])
            .arg(path)
            .arg(body)
            .status();
        assert!(done.unwrap().success());
    }

    #[test]
    fn a_dead_watcher_ends_the_hold_and_comes_back() {
        let path = fake(
            "dies",
            r#"echo '{"ev":"ready","proto":1}'
read line
echo '{"ev":"hold","key":"dictate","down":true}'
sleep 0.2"#,
        );
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let w = Watcher::new(
            path.clone(),
            Arc::new(move |m| drop(tx.lock().unwrap().send(m))),
        );
        w.start(Duration::from_secs(3));
        assert!(w.running());
        let next = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(next(), KeyMsg::Changed);
        assert!(matches!(next(), KeyMsg::Event(v) if v["down"] == true));
        assert!(matches!(next(), KeyMsg::Event(v) if v["ev"] == "stray"));
        assert!(matches!(next(), KeyMsg::Event(v) if v["down"] == false));
        assert_eq!(next(), KeyMsg::Changed);
        assert!(matches!(next(), KeyMsg::Error(_)));
        assert_eq!(next(), KeyMsg::Changed, "started again");
        w.stop();
        assert!(!w.running());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_dropped_watcher_is_a_stopped_one() {
        let pid = std::env::temp_dir().join(format!("kpb-qw-pid-{}", std::process::id()));
        let body = format!(
            "echo $$ > {}\necho '{{\"ev\":\"ready\"}}'\ncat >/dev/null",
            pid.display()
        );
        let (w, _rx, path) = watcher("dropped", &body);
        w.start(Duration::from_secs(3));
        assert!(w.running());
        let n = std::fs::read_to_string(&pid).unwrap();
        let there = || Path::new("/proc").join(n.trim()).exists();
        assert!(there());
        drop(w);
        assert!(!there(), "hold-watch runs on");
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(pid);
    }

    #[test]
    fn a_missing_watcher_refuses_with_a_reason() {
        let w = Watcher::new("/nonexistent/x11-bridge".into(), Arc::new(|_| {}));
        w.start(Duration::from_secs(3));
        let v = w.set_keys(Keys {
            dictate: "right-control".into(),
            ..Keys::off()
        });
        assert!(
            v["refused"]["dictate"]
                .as_str()
                .unwrap()
                .contains("started")
        );
        w.stop();
    }

    fn watcher(name: &str, body: &str) -> (Watcher, mpsc::Receiver<KeyMsg>, PathBuf) {
        let path = fake(name, body);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |m| drop(tx.lock().unwrap().send(m)));
        (Watcher::new(path.clone(), sink), rx, path)
    }

    fn dictate() -> Keys {
        Keys {
            dictate: "right-control".into(),
            ..Keys::off()
        }
    }

    #[test]
    fn a_start_right_after_a_stop_is_not_lost() {
        let body = "echo '{\"ev\":\"ready\"}'\ncat >/dev/null";
        let (w, _rx, path) = watcher("again", body);
        for _ in 0..20 {
            w.start(Duration::from_secs(3));
            assert!(w.running());
            w.stop();
            assert!(!w.running());
        }
        w.start(Duration::from_secs(3));
        assert!(w.running());
        w.stop();
        let _ = std::fs::remove_file(path);
        // The same while the supervisor waits after a crash.
        let (w, rx, path) = watcher("again2", "exit 1");
        w.start(Duration::from_secs(3));
        while !matches!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            KeyMsg::Error(_)
        ) {}
        w.stop();
        write_program(&path, body);
        w.start(Duration::from_secs(3));
        assert!(w.running());
        w.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_slow_start_is_no_problem_yet() {
        let body = "sleep 0.4\necho '{\"ev\":\"ready\"}'\ncat >/dev/null";
        let (w, rx, path) = watcher("slow", body);
        w.start(Duration::from_millis(50));
        assert!(!w.running());
        assert_eq!(w.why_down(), None);
        assert_eq!(w.set_keys(dictate())["bound"], json!(["dictate"]));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            KeyMsg::Changed
        );
        assert!(w.running());
        w.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_watcher_that_does_not_answer_binds_nothing() {
        let (w, _rx, path) = watcher("mute", "echo '{\"ev\":\"ready\"}'\ncat >/dev/null");
        w.start(Duration::from_secs(3));
        let v = w.set_keys(dictate());
        assert_eq!(v["bound"], json!([]));
        assert!(
            v["refused"]["dictate"]
                .as_str()
                .unwrap()
                .contains("did not answer")
        );
        w.stop();
        let _ = std::fs::remove_file(path);
    }

    /// Locked: the watcher gets "off" for every key, which ends a hold there;
    /// unlocked: the keys again.
    #[test]
    fn a_locked_screen_takes_the_keys_away_and_gives_them_back() {
        let seen = std::env::temp_dir().join(format!("kpb-qw-seen-{}", std::process::id()));
        let body = format!("echo '{{\"ev\":\"ready\"}}'\ncat > {}", seen.display());
        let (w, _rx, path) = watcher("lock", &body);
        w.start(Duration::from_secs(3));
        // Not answered by the stand-in; only what it was sent counts.
        lock(&w.state).keys = Some(dictate());
        w.lock(true);
        w.lock(true);
        // The app is not told that its keys are gone for good.
        assert_eq!(w.set_keys(dictate())["bound"], json!(["dictate"]));
        w.lock(false);
        let read = || std::fs::read_to_string(&seen).unwrap_or_default();
        let until = Instant::now() + Duration::from_secs(5);
        while read().lines().count() < 4 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        w.stop();
        let lines: Vec<String> = read()
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                v["dictate"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            lines,
            ["off", "off", "off", "right-control"],
            "start, lock, keys while locked, unlock"
        );
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(seen);
    }
}
