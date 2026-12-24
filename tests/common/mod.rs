//! A desktop for `quick-write` on a private session bus: KWin, kglobalaccel, the
//! portal, the accessibility switch and the lock screen are played by the test,
//! and every call that reaches them is recorded. `None` without `dbus-daemon`.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dbus::Message;
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::channel::{Channel, MatchingReceiver, Sender};
use dbus::message::MatchRule;
use serde_json::{Value, json};

const NAMES: [&str; 5] = [
    "org.kde.KWin",
    "org.kde.kglobalaccel",
    "org.freedesktop.portal.Desktop",
    "org.a11y.Bus",
    "org.freedesktop.ScreenSaver",
];
pub const WAIT: Duration = Duration::from_secs(10);
pub const FIXED: &str = "claude-quick-write-test.App";

#[derive(Default, PartialEq)]
pub enum Portal {
    /// Takes requests and never finishes one.
    #[default]
    Mute,
    Refuses,
    /// Gives the permission, with a token.
    Allows,
}

/// The portal's answer to a request: its handle, and the signal with the
/// result.
fn portal_answer(msg: &Message, options: &PropMap, results: PropMap) -> Vec<Message> {
    let token = |k: &str| options[k].0.as_str().unwrap().to_owned();
    let sender = msg.sender().unwrap().to_string();
    let who = sender[1..].replace('.', "_");
    let path = |kind: &str, t: &str| format!("/org/freedesktop/portal/desktop/{kind}/{who}/{t}");
    let handle = path("request", &token("handle_token"));
    let mut results = results;
    if options.contains_key("session_handle_token") {
        let session = path("session", &token("session_handle_token"));
        results.insert("session_handle".into(), Variant(Box::new(session)));
    }
    let done = Message::new_signal(&*handle, "org.freedesktop.portal.Request", "Response");
    vec![
        msg.method_return()
            .append1(dbus::Path::from(handle.clone())),
        done.unwrap().append2(0u32, results),
    ]
}

/// What the fake desktop is like.
#[derive(Default)]
pub struct Desktop {
    pub calls: Vec<String>,
    /// Loaded KWin scripts and their numbers.
    pub scripts: Vec<(String, i32)>,
    /// Which script a path leads to: the first one with the number.
    pub paths: BTreeMap<i32, String>,
    /// Their texts, in the order they were loaded.
    pub files: Vec<String>,
    /// The same by name, and which of them ran.
    pub texts: BTreeMap<String, String>,
    pub ran: BTreeSet<String>,
    /// KWin does not answer for the short scripts.
    pub hangs: bool,
    pub accessibility: bool,
    pub portal: Portal,
    /// The token that each session was asked for with.
    pub tokens: Vec<Option<String>>,
    /// The portal is replaced by a new one, once.
    pub portal_restarts: bool,
    /// kglobalaccel is replaced by a new one without any key, once.
    pub kga_restarts: bool,
    /// `None`: the lock screen gives an error.
    pub locked: Option<bool>,
    /// kglobalaccel: the keys by (component, action), kept when its owner dies.
    pub shortcuts: BTreeMap<(String, String), Vec<i32>>,
    /// Shortcuts of several keys, one after the other.
    pub sequences: BTreeMap<(String, String), Vec<i32>>,
    /// Like Plasma 6.6: a key that anybody lists is given to nobody else.
    pub one_owner: bool,
    /// Components whose program is gone: their keys are listed, not held.
    pub idle: BTreeSet<String>,
    /// It answers every change with an error.
    pub no_changes: bool,
    /// Signals of kglobalaccel to send: component, action, `Pressed` and so on.
    pub signals: Vec<(String, String, &'static str)>,
}

fn component_path(component: &str) -> dbus::Path<'static> {
    let name = component.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    format!("/component/{name}").into()
}

impl Desktop {
    /// The actions of a component of kglobalaccel, and their keys.
    pub fn actions(&self, component: &str) -> Vec<(&str, &[i32])> {
        let all = self.shortcuts.iter();
        all.filter(|((c, _), _)| c == component)
            .map(|((_, a), k)| (a.as_str(), k.as_slice()))
            .collect()
    }

    fn answer(&mut self, msg: &Message) -> Vec<Message> {
        let member = msg.member().map(|m| m.to_string()).unwrap_or_default();
        let iface = msg.interface().map(|i| i.to_string()).unwrap_or_default();
        self.calls.push(format!("{iface}.{member}"));
        let ok = msg.method_return();
        if self.no_changes
            && matches!(
                member.as_str(),
                "doRegister" | "setShortcutKeys" | "setInactive"
            )
        {
            return vec![msg.error(&"org.freedesktop.DBus.Error.Failed".into(), c"busy")];
        }
        match member.as_str() {
            "Get" => {
                let (_, name): (String, String) = msg.read2().unwrap();
                vec![match name.as_str() {
                    "IsEnabled" => ok.append1(Variant(self.accessibility)),
                    "ScreenReaderEnabled" => ok.append1(Variant(false)),
                    _ => ok.append1(Variant(2u32)),
                }]
            }
            "GetAll" => {
                let mut all = PropMap::new();
                all.insert("version".into(), Variant(Box::new(2u32)));
                vec![ok.append1(all)]
            }
            "Set" => {
                let (_, _, v): (String, String, Variant<Box<dyn RefArg>>) = msg.read3().unwrap();
                self.accessibility = v.0.as_i64() == Some(1);
                vec![ok]
            }
            "GetActive" => vec![match self.locked {
                Some(l) => ok.append1(l),
                None => msg.error(
                    &"org.freedesktop.DBus.Error.Failed".into(),
                    c"no lock screen",
                ),
            }],
            "Introspect" => {
                let nodes: String = self
                    .paths
                    .keys()
                    .map(|n| format!("<node name=\"Script{n}\"/>"))
                    .collect();
                vec![ok.append1(format!("<node>{nodes}</node>"))]
            }
            "loadScript" => {
                let (_, name): (String, String) = msg.read2().unwrap();
                let id = self.scripts.len() as i32;
                self.ran.remove(&name);
                self.paths.entry(id).or_insert_with(|| name.clone());
                self.scripts.push((name, id));
                let text = std::fs::read_to_string(msg.get1::<String>().unwrap()).unwrap();
                self.texts
                    .insert(self.scripts.last().unwrap().0.clone(), text.clone());
                self.files.push(text);
                vec![ok.append1(id)]
            }
            "unloadScript" => {
                let name: String = msg.read1().unwrap();
                let before = self.scripts.len();
                self.scripts.retain(|(n, _)| *n != name);
                self.paths.retain(|_, n| *n != name);
                vec![ok.append1(self.scripts.len() < before)]
            }
            "isScriptLoaded" => {
                let name: String = msg.read1().unwrap();
                vec![ok.append1(self.scripts.iter().any(|(n, _)| *n == name))]
            }
            "run" => {
                let path = msg.path().unwrap().to_string();
                let id: i32 = path.rsplit("Script").next().unwrap().parse().unwrap();
                let Some(name) = self.paths.get(&id) else {
                    let e = "org.freedesktop.DBus.Error.UnknownObject";
                    return vec![msg.error(&e.into(), c"no such object path")];
                };
                if !self.ran.insert(name.clone()) {
                    // It runs already: nobody gets a result.
                    return vec![ok];
                }
                let fixed = name.starts_with(FIXED);
                if self.hangs && !fixed {
                    return Vec::new();
                }
                let text = &self.texts[name];
                let to = text.split('"').nth(1).unwrap();
                let (member, arg) = if fixed {
                    ("active", r#"{"id":"","hud":false}"#)
                } else {
                    ("result", "[]")
                };
                let m = Message::new_method_call(to, "/Bridge", "org.kde.KWinPortalBridge", member);
                vec![ok, m.unwrap().append1(arg)]
            }
            "CreateSession" if self.portal == Portal::Allows => {
                portal_answer(msg, &msg.read1().unwrap(), PropMap::new())
            }
            "SelectDevices" => {
                let (_, options): (dbus::Path, PropMap) = msg.read2().unwrap();
                self.tokens.push(
                    options
                        .get("restore_token")
                        .and_then(|t| t.0.as_str().map(str::to_owned)),
                );
                portal_answer(msg, &options, PropMap::new())
            }
            "Start" => {
                let (_, _, options): (dbus::Path, String, PropMap) = msg.read3().unwrap();
                let mut results = PropMap::new();
                results.insert("devices".into(), Variant(Box::new(1u32)));
                results.insert("restore_token".into(), Variant(Box::new("t1".to_owned())));
                portal_answer(msg, &options, results)
            }
            "CreateSession" if self.portal == Portal::Refuses => {
                vec![msg.error(&"org.freedesktop.DBus.Error.Failed".into(), c"no")]
            }
            "getComponent" => {
                let name: String = msg.read1().unwrap();
                if self.actions(&name).is_empty() {
                    let e = "org.kde.kglobalaccel.NoSuchComponent";
                    return vec![msg.error(&e.into(), c"none")];
                }
                vec![ok.append1(component_path(&name))]
            }
            "shortcutNames" => {
                let path = msg.path().unwrap().to_string();
                let all = self.shortcuts.keys();
                let names = all.filter(|(c, _)| *component_path(c) == *path);
                vec![ok.append1(names.map(|(_, a)| a.clone()).collect::<Vec<_>>())]
            }
            "isActive" => {
                let path = msg.path().unwrap().to_string();
                let all = self.shortcuts.iter();
                let mut present = all.filter(|((c, _), keys)| {
                    *component_path(c) == *path && !keys.is_empty() && !self.idle.contains(c)
                });
                vec![ok.append1(present.next().is_some())]
            }
            "cleanUp" => {
                let path = msg.path().unwrap().to_string();
                self.shortcuts
                    .retain(|(c, _), keys| *component_path(c) != *path || !keys.is_empty());
                vec![ok.append1(true)]
            }
            "globalShortcutsByKey" => {
                let ((keys,), (kind,)): ((Vec<i32>,), (i32,)) = msg.read2().unwrap();
                // Equal, else Shadows: only part of a sequence.
                let all = [&self.shortcuts, &self.sequences][kind as usize].iter();
                let users = all.filter(|(_, k)| k.contains(&keys[0]));
                let infos = users.map(|((c, a), k)| {
                    let s = String::new;
                    let (a, c) = (a.clone(), c.clone());
                    let context = "default".to_owned();
                    // Only the first key of a sequence is told.
                    let keys = if kind == 0 { k.clone() } else { vec![k[0]] };
                    (a, s(), c, s(), context, s(), keys, Vec::<i32>::new())
                });
                vec![ok.append1(infos.collect::<Vec<_>>())]
            }
            "setShortcutKeys" => {
                let (id, mut keys, _): (Vec<String>, Vec<(Vec<i32>,)>, u32) = msg.read3().unwrap();
                for k in keys.iter_mut().filter(|_| self.one_owner) {
                    if self.shortcuts.values().any(|other| other.contains(&k.0[0])) {
                        k.0 = vec![0; 4];
                    }
                }
                let codes = keys.iter().map(|k| k.0[0]).collect();
                self.shortcuts.insert((id[0].clone(), id[1].clone()), codes);
                vec![ok.append1(keys)]
            }
            "setInactive" => {
                let id: Vec<String> = msg.read1().unwrap();
                if let Some(keys) = self.shortcuts.get_mut(&(id[0].clone(), id[1].clone())) {
                    keys.clear();
                }
                vec![ok]
            }
            "unregister" => {
                let id: (String, String) = msg.read2().unwrap();
                vec![ok.append1(self.shortcuts.remove(&id).is_some())]
            }
            _ => vec![ok],
        }
    }
}

pub struct Bus {
    daemon: Child,
    pub address: String,
    desktop: Arc<Mutex<Desktop>>,
    _dir: tempfile::TempDir,
}

impl Bus {
    pub fn desktop(&self) -> MutexGuard<'_, Desktop> {
        self.desktop.lock().unwrap()
    }

    /// Wait until the desktop looks like this.
    pub fn until(&self, what: &str, is_so: impl Fn(&Desktop) -> bool) {
        let end = Instant::now() + WAIT;
        while !is_so(&self.desktop()) {
            assert!(Instant::now() < end, "{what}: {:?}", self.desktop().scripts);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

pub fn bus() -> Option<Bus> {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bus.conf");
    // No service files: nothing can be started by a name.
    std::fs::write(
        &config,
        format!(
            r#"<busconfig><type>session</type><listen>unix:dir={}</listen>
            <policy context="default"><allow send_destination="*" eavesdrop="true"/>
            <allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"#,
            dir.path().display()
        ),
    )
    .unwrap();
    let daemon = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut daemon) = daemon else {
        eprintln!("skipped: no dbus-daemon");
        return None;
    };
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim().to_owned();
    let desktop = Arc::new(Mutex::new(Desktop {
        locked: Some(false),
        ..Desktop::default()
    }));
    let (seen, state, at) = (desktop.clone(), desktop.clone(), address.clone());
    let (ready, is_ready) = mpsc::channel();
    std::thread::spawn(move || {
        let mut channel = Channel::open_private(&at).unwrap();
        channel.register().unwrap();
        let conn = Connection::from(channel);
        for name in NAMES {
            conn.request_name(name, false, true, false).unwrap();
        }
        conn.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, conn| {
                let answers = seen.lock().unwrap().answer(&msg);
                for m in answers {
                    let _ = conn.send(m);
                }
                true
            }),
        );
        ready.send(()).unwrap();
        while conn.process(Duration::from_millis(20)).is_ok() {
            for (component, action, what) in std::mem::take(&mut state.lock().unwrap().signals) {
                let iface = "org.kde.kglobalaccel.Component";
                let name = format!("globalShortcut{what}");
                let m = Message::new_signal(&*component_path(&component), iface, name).unwrap();
                conn.send(m.append3(component, action, 0i64)).unwrap();
            }
            if std::mem::take(&mut state.lock().unwrap().portal_restarts) {
                let portal = "org.freedesktop.portal.Desktop";
                conn.release_name(portal).unwrap();
                conn.request_name(portal, false, true, false).unwrap();
            }
            if std::mem::take(&mut state.lock().unwrap().kga_restarts) {
                let kga = "org.kde.kglobalaccel";
                conn.release_name(kga).unwrap();
                state.lock().unwrap().shortcuts.clear();
                conn.request_name(kga, false, true, false).unwrap();
            }
        }
    });
    is_ready.recv_timeout(Duration::from_secs(5)).unwrap();
    Some(Bus {
        daemon,
        address,
        desktop,
        _dir: dir,
    })
}

pub fn start(bus: &Bus, home: &Path) -> (Child, Receiver<Value>) {
    let program = Path::new(env!("CARGO_BIN_EXE_kwin-portal-bridge"));
    // Any file will do as the key watcher: it must not be started.
    start_with(bus, home, program, program)
}

pub fn start_with(
    bus: &Bus,
    home: &Path,
    program: &Path,
    x11_bridge: &Path,
) -> (Child, Receiver<Value>) {
    start_as(bus, home, program, x11_bridge, "test.App")
}

/// A profile has an app id of its own.
pub fn start_as(
    bus: &Bus,
    home: &Path,
    program: &Path,
    x11_bridge: &Path,
    app_id: &str,
) -> (Child, Receiver<Value>) {
    let run = home.join("run");
    std::fs::create_dir_all(&run).unwrap();
    let mut child = Command::new(program)
        .args(["quick-write", "--own-pid", &std::process::id().to_string()])
        .args(["--hud-title", "x", "--app-id", app_id, "--ax-lease"])
        .arg("--x11-bridge")
        .arg(x11_bridge)
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_RUNTIME_DIR", &run)
        .env("XDG_CURRENT_DESKTOP", "KDE")
        .env("WAYLAND_DISPLAY", "nowhere")
        .env("DISPLAY", ":99")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        // Never the machine's own.
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            let v: Value = serde_json::from_str(&l).unwrap();
            // The reader goes away with the receiver: a closed stdout.
            if tx.send(v).is_err() {
                return;
            }
        }
    });
    (child, rx)
}

pub fn code(child: &mut Child) -> Option<i32> {
    for _ in 0..100 {
        if let Some(s) = child.try_wait().unwrap() {
            return s.code();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    panic!("still running");
}

pub fn files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(files(&e.path()));
        } else {
            out.push(e.path().display().to_string());
        }
    }
    out
}

/// The child's pipes, and requests with their answers.
pub struct Talk {
    pub stdin: ChildStdin,
    pub lines: Receiver<Value>,
    pub events: Vec<Value>,
    next: u64,
}

impl Talk {
    pub fn new(child: &mut Child, lines: Receiver<Value>) -> Self {
        Self {
            stdin: child.stdin.take().unwrap(),
            lines,
            events: Vec::new(),
            next: 0,
        }
    }

    pub fn send(&mut self, mut request: Value) -> u64 {
        self.next += 1;
        request["id"] = json!(self.next);
        writeln!(self.stdin, "{request}").unwrap();
        self.next
    }

    /// Lines without this id are kept in `events`.
    pub fn answer(&mut self, id: u64) -> Value {
        loop {
            let v = self.lines.recv_timeout(WAIT).unwrap();
            if v["id"] == json!(id) {
                return v;
            }
            self.events.push(v);
        }
    }

    pub fn ask(&mut self, request: Value) -> Value {
        let id = self.send(request);
        self.answer(id)
    }

    /// Wait for capabilities like this, in an event that was not looked at yet.
    pub fn caps(&mut self, is_so: impl Fn(&Value) -> bool) -> Value {
        self.caps_event(|v| is_so(&v["caps"]))["caps"].clone()
    }

    /// The same with the keys that come with them.
    pub fn caps_event(&mut self, is_so: impl Fn(&Value) -> bool) -> Value {
        let mut seen = std::mem::take(&mut self.events).into_iter();
        loop {
            let v = seen.next().unwrap_or_else(|| {
                let v = self.lines.recv_timeout(WAIT);
                v.expect("no such capabilities")
            });
            if v["ev"] == "caps" && is_so(&v) {
                self.events.extend(seen);
                return v;
            }
        }
    }
}
