//! Loading and running one KWin script.
//!
//! KWin numbers scripts by the length of its list (`Scripting::loadScript`),
//! so after an unload the next script gets the number, and the D-Bus path
//! `/Scripting/Script<n>`, of one that is still loaded. `run` then goes to the
//! wrong script and `stop` ends it. [`start`] therefore looks at the paths that
//! are taken, fills the list up with placeholders until its script has a path
//! of its own, and nothing here uses `stop`: scripts end by their name. Between
//! that look and the load nobody else may load: a lock file keeps the processes
//! of this program (Quick write, Computer Use, other profiles) apart.
//!
//! A call that got no answer in time may still be carried out later. So after
//! every failure the unload is sent as well, without waiting for it: KWin
//! handles the messages of one connection in order, and nothing stays loaded.
//!
//! A process that is killed between the load and the unload can send nothing any
//! more. `quick-write` therefore writes the names of its short scripts to a
//! [`Journal`], and the guard process that reads it unloads what is left.
//!
//! No other file may load a script on its own: a test looks for that.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dbus::Message;
use dbus::blocking::Connection;
use dbus::channel::Sender;

const KWIN: &str = "org.kde.KWin";
const SCRIPTING: &str = "/Scripting";
const SCRIPTING_IFACE: &str = "org.kde.kwin.Scripting";
/// More placeholders than KWin has scripts loaded are never needed.
const MAX_PLACEHOLDERS: usize = 16;

/// The parts of KWin that [`start`] uses.
pub trait Host {
    /// Numbers of the script objects that exist.
    fn taken(&self) -> Result<Vec<i32>>;
    /// The number the script got; negative: refused.
    fn load(&self, name: &str) -> Result<i32>;
    fn run(&self, id: i32) -> Result<()>;
    fn unload(&self, name: &str) -> Result<()>;
    /// Unload without waiting for an answer.
    fn forget(&self, name: &str);
    /// Held while a script is loaded and run.
    fn exclusive(&self) -> Option<File> {
        None
    }
}

/// Each of the others needs a few ms, unless KWin hangs: then all wait, as long
/// as they would wait for an answer. `None`: go on without. A question that
/// fails is better than none asked.
fn lock(limit: Duration) -> Option<File> {
    static SAID: Once = Once::new();
    let dir = crate::util::runtime_base().join("kwin-portal-bridge");
    lock_in(&dir, limit)
        .inspect_err(|e| {
            SAID.call_once(|| {
                let line = "[kwin-portal-bridge] KWin scripts are loaded without the lock";
                // Not `eprintln!`: that panics when nobody reads stderr.
                let _ = writeln!(std::io::stderr(), "{line}: {e:#}");
            });
        })
        .ok()
}

fn lock_in(dir: &Path, limit: Duration) -> Result<File> {
    std::fs::create_dir_all(dir).context("runtime directory")?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("kwin-script.lock"))
        .context("lock file")?;
    wait_for(limit, || file.try_lock())?;
    Ok(file)
}

/// Waits only for others that have it, not where locking does not work at all.
fn wait_for(
    limit: Duration,
    mut attempt: impl FnMut() -> std::result::Result<(), TryLockError>,
) -> Result<()> {
    let until = Instant::now() + limit;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => bail!("another program has it"),
            Err(TryLockError::Error(e)) => return Err(e).context("lock file"),
        }
    }
}

/// Load the script as `name` and run it. Nothing stays loaded on `Err`.
pub fn start(host: &impl Host, name: &str) -> Result<()> {
    let _alone = host.exclusive();
    let mut placeholders: Vec<String> = Vec::new();
    let result = load_on_a_free_path(host, name, &mut placeholders).and_then(|id| host.run(id));
    for p in &placeholders {
        if result.is_err() || host.unload(p).is_err() {
            host.forget(p);
        }
    }
    if result.is_err() {
        host.forget(name);
    }
    result
}

fn load_on_a_free_path(
    host: &impl Host,
    name: &str,
    placeholders: &mut Vec<String>,
) -> Result<i32> {
    let taken = host.taken()?;
    for n in 0..=MAX_PLACEHOLDERS {
        let id = host.load(name)?;
        if id < 0 {
            bail!("KWin refused to load the script {name}");
        }
        if !taken.contains(&id) {
            return Ok(id);
        }
        // Take the number with a script that never runs, and try the next.
        host.unload(name)?;
        let p = placeholder(name, n);
        placeholders.push(p.clone());
        host.load(&p)?;
    }
    bail!("KWin has no free script number for {name}")
}

fn placeholder(name: &str, n: usize) -> String {
    format!("{name}-placeholder{n}")
}

/// Unload the script `name` and whatever a [`start`] that was cut off left with
/// it. When KWin does not answer in time it still does it later.
pub fn remove(host: &impl Host, name: &str) -> Result<()> {
    for n in 0..=MAX_PLACEHOLDERS {
        host.forget(&placeholder(name, n));
    }
    host.unload(name).inspect_err(|_| host.forget(name))
}

/// Names of the short scripts that may be loaded right now, one line each:
/// `+name` before the load, `-name` after the unload was sent.
#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Open>>);

#[derive(Default)]
struct Open {
    names: BTreeSet<String>,
    to: Option<Box<dyn Write + Send>>,
}

impl Open {
    fn write(&mut self, line: &str) {
        // A guard that is gone is replaced, and the new one gets all names.
        if let Some(to) = &mut self.to {
            let _ = writeln!(to, "{line}").and_then(|()| to.flush());
        }
    }
}

impl Journal {
    fn lock(&self) -> MutexGuard<'_, Open> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A (new) guard reads from here on.
    pub fn open(&self, to: impl Write + Send + 'static) {
        let mut o = self.lock();
        o.to = Some(Box::new(to));
        for n in o.names.clone() {
            o.write(&format!("+{n}"));
        }
    }

    /// No further scripts; the guard sees the end of its input.
    pub fn close(&self) {
        self.lock().to = None;
    }

    /// `Err`: nobody would clean up, so nothing may be loaded.
    fn begin(&self, name: &str) -> Result<()> {
        let mut o = self.lock();
        if o.to.is_none() {
            bail!("Quick write is not active");
        }
        o.names.insert(name.to_owned());
        o.write(&format!("+{name}"));
        Ok(())
    }

    fn end(&self, name: &str) {
        let mut o = self.lock();
        if o.names.remove(name) {
            o.write(&format!("-{name}"));
        }
    }
}

/// The guard's side: read until the end of the input; the names that are open
/// then.
pub fn left_open(mut from: impl BufRead) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut line = Vec::new();
    while matches!(from.read_until(b'\n', &mut line), Ok(1..)) {
        let text = String::from_utf8_lossy(&line).trim().to_owned();
        if let Some(n) = text.strip_prefix('+') {
            names.insert(n.to_owned());
        } else if let Some(n) = text.strip_prefix('-') {
            names.remove(n);
        }
        line.clear();
    }
    names
}

/// A script that is unloaded when this is dropped, on every way out.
pub struct Short<'a, H: Host> {
    host: &'a H,
    name: &'a str,
    journal: Option<&'a Journal>,
}

impl<'a, H: Host> Short<'a, H> {
    pub fn start(host: &'a H, name: &'a str, journal: Option<&'a Journal>) -> Result<Self> {
        if let Some(j) = journal {
            j.begin(name)?;
        }
        let short = Self {
            host,
            name,
            journal,
        };
        start(host, name)?;
        Ok(short)
    }
}

impl<H: Host> Drop for Short<'_, H> {
    fn drop(&mut self) {
        // The result is here already: no need to wait for the end of the script.
        self.host.forget(self.name);
        if let Some(j) = self.journal {
            j.end(self.name);
        }
    }
}

/// The last line of a short script: it unloads itself, also when the process
/// that asked is gone by then.
pub fn unload_itself(name: &str) -> String {
    format!("callDBus({KWIN:?}, {SCRIPTING:?}, {SCRIPTING_IFACE:?}, \"unloadScript\", {name:?});")
}

/// KWin over D-Bus; `file` is the script.
pub struct KWin<'a, T: Fn() -> Duration> {
    pub conn: &'a Connection,
    pub file: &'a str,
    /// Limit of the next call.
    pub timeout: T,
}

impl<T: Fn() -> Duration> KWin<'_, T> {
    fn call<A: dbus::arg::AppendAll, R: dbus::arg::ReadAll + 'static>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        args: A,
    ) -> Result<R> {
        self.conn
            .with_proxy(KWIN, path.to_owned(), (self.timeout)())
            .method_call(iface, member, args)
            .with_context(|| format!("KWin {member}"))
    }
}

impl<T: Fn() -> Duration> Host for KWin<'_, T> {
    fn exclusive(&self) -> Option<File> {
        lock((self.timeout)())
    }

    fn taken(&self) -> Result<Vec<i32>> {
        let (xml,): (String,) = self.call(
            SCRIPTING,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            (),
        )?;
        Ok(script_numbers(&xml))
    }

    fn load(&self, name: &str) -> Result<i32> {
        let (id,) = self.call(SCRIPTING, SCRIPTING_IFACE, "loadScript", (self.file, name))?;
        Ok(id)
    }

    fn run(&self, id: i32) -> Result<()> {
        // Answers once the file was read.
        let path = format!("{SCRIPTING}/Script{id}");
        self.call(&path, "org.kde.kwin.Script", "run", ())
    }

    fn unload(&self, name: &str) -> Result<()> {
        let (_gone,): (bool,) = self.call(SCRIPTING, SCRIPTING_IFACE, "unloadScript", (name,))?;
        Ok(())
    }

    fn forget(&self, name: &str) {
        if let Ok(mut m) =
            Message::new_method_call(KWIN, SCRIPTING, SCRIPTING_IFACE, "unloadScript")
        {
            m.set_no_reply(true);
            let _ = self.conn.send(m.append1(name));
            self.conn.channel().flush();
        }
    }
}

/// `<node name="Script12"/>` children of an introspection.
fn script_numbers(xml: &str) -> Vec<i32> {
    xml.split("<node name=\"Script")
        .skip(1)
        .filter_map(|p| p.split('"').next()?.parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// KWin's numbering: a script gets the length of the list, and the path
    /// only when it is free.
    #[derive(Default)]
    struct Fake {
        list: RefCell<Vec<(String, i32)>>,
        /// Which script a path leads to.
        paths: RefCell<Vec<(i32, String)>>,
        ran: RefCell<Vec<String>>,
        /// From this call on nothing is answered, but it is carried out.
        mute_after: Cell<Option<u32>>,
        calls: Cell<u32>,
    }

    impl Fake {
        fn answer(&self) -> Result<()> {
            self.calls.set(self.calls.get() + 1);
            if self.mute_after.get().is_some_and(|n| self.calls.get() > n) {
                bail!("no answer");
            }
            Ok(())
        }
        fn names(&self) -> Vec<String> {
            self.list.borrow().iter().map(|(n, _)| n.clone()).collect()
        }
        fn remove(&self, name: &str) {
            self.list.borrow_mut().retain(|(n, _)| n != name);
            self.paths.borrow_mut().retain(|(_, n)| n != name);
        }
    }

    impl Host for Fake {
        fn taken(&self) -> Result<Vec<i32>> {
            self.answer()?;
            Ok(self.paths.borrow().iter().map(|(i, _)| *i).collect())
        }
        fn load(&self, name: &str) -> Result<i32> {
            let id = self.list.borrow().len() as i32;
            self.list.borrow_mut().push((name.into(), id));
            if !self.paths.borrow().iter().any(|(i, _)| *i == id) {
                self.paths.borrow_mut().push((id, name.into()));
            }
            self.answer().map(|()| id)
        }
        fn run(&self, id: i32) -> Result<()> {
            let paths = self.paths.borrow();
            let (_, name) = paths.iter().find(|(i, _)| *i == id).unwrap();
            self.ran.borrow_mut().push(name.clone());
            self.answer()
        }
        fn unload(&self, name: &str) -> Result<()> {
            self.remove(name);
            self.answer()
        }
        fn forget(&self, name: &str) {
            self.remove(name);
        }
    }

    #[test]
    fn a_script_never_runs_on_the_path_of_another() {
        let kwin = Fake::default();
        start(&kwin, "a").unwrap();
        start(&kwin, "b").unwrap();
        start(&kwin, "c").unwrap();
        kwin.unload("a").unwrap();
        // The next number is c's.
        start(&kwin, "d").unwrap();
        assert_eq!(*kwin.ran.borrow(), ["a", "b", "c", "d"]);
        assert_eq!(kwin.names(), ["b", "c", "d"], "no placeholder is left");
        kwin.unload("b").unwrap();
        kwin.unload("c").unwrap();
        start(&kwin, "e").unwrap();
        assert_eq!(kwin.ran.borrow().last().unwrap(), "e");
        assert_eq!(kwin.names(), ["d", "e"]);
    }

    #[test]
    fn nothing_stays_loaded_wherever_kwin_stops_answering() {
        for n in 0..8 {
            let kwin = Fake::default();
            start(&kwin, "old").unwrap();
            start(&kwin, "other").unwrap();
            kwin.unload("old").unwrap();
            kwin.mute_after.set(Some(kwin.calls.get() + n));
            let result = start(&kwin, "new");
            if result.is_err() {
                assert_eq!(kwin.names(), ["other"], "after {n} answers");
            } else {
                assert_eq!(kwin.names(), ["other", "new"], "after {n} answers");
            }
        }
    }

    #[test]
    fn the_lock_waits_only_for_somebody_who_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let short = Duration::from_millis(60);
        let held = lock_in(dir.path(), short).unwrap();
        let started = Instant::now();
        assert!(lock_in(dir.path(), short).is_err());
        assert!(started.elapsed() >= short, "somebody has it: waited");
        drop(held);
        lock_in(dir.path(), short).unwrap();

        let started = Instant::now();
        let no_locks = || Err(TryLockError::Error(std::io::ErrorKind::Unsupported.into()));
        assert!(wait_for(Duration::from_secs(60), no_locks).is_err());
        assert!(started.elapsed() < Duration::from_secs(10), "went on");
    }

    #[test]
    fn the_lock_file_never_touches_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, lock) = (dir.path().join("mine"), dir.path().join("kwin-script.lock"));
        std::fs::write(&mine, "text").unwrap();
        std::os::unix::fs::symlink(&mine, &lock).unwrap();
        assert!(lock_in(dir.path(), Duration::ZERO).is_err());
        std::fs::remove_file(&lock).unwrap();
        std::fs::hard_link(&mine, &lock).unwrap();
        lock_in(dir.path(), Duration::ZERO).unwrap();
        assert_eq!(std::fs::read_to_string(&mine).unwrap(), "text");
    }

    /// Only this file knows how KWin numbers its scripts.
    #[test]
    fn nothing_else_loads_or_runs_kwin_scripts() {
        fn look(dir: &std::path::Path, files: &mut u32) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    look(&path, files);
                    continue;
                }
                if path.ends_with("src/kwin_script.rs") {
                    continue;
                }
                *files += 1;
                let text = std::fs::read_to_string(&path).unwrap();
                let text = text.replace("unloadScript", "");
                for raw in [
                    "loadScript",
                    "loadDeclarativeScript",
                    "/Scripting/Script",
                    "org.kde.kwin.Script\"",
                ] {
                    assert!(!text.contains(raw), "{}: {raw}", path.display());
                }
            }
        }
        let mut files = 0;
        look(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        assert!(files > 20, "{files} files");
    }

    #[derive(Clone, Default)]
    struct Pipe(Arc<Mutex<Vec<u8>>>);

    impl Write for Pipe {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Pipe {
        fn left(&self) -> Vec<String> {
            let bytes = self.0.lock().unwrap().clone();
            left_open(&bytes[..]).into_iter().collect()
        }
    }

    #[test]
    fn a_short_script_is_unloaded_on_every_way_out_and_the_guard_knows_it() {
        let (kwin, journal, pipe) = (Fake::default(), Journal::default(), Pipe::default());
        assert!(Short::start(&kwin, "early", Some(&journal)).is_err());
        assert!(kwin.names().is_empty(), "no guard, no script");

        journal.open(pipe.clone());
        let short = Short::start(&kwin, "a", Some(&journal)).unwrap();
        // A kill now: the guard has the name. Also a guard that came later.
        assert_eq!(pipe.left(), ["a"]);
        let second = Pipe::default();
        journal.open(second.clone());
        assert_eq!(second.left(), ["a"]);
        drop(short);
        assert!(kwin.names().is_empty() && second.left().is_empty());

        kwin.mute_after.set(Some(kwin.calls.get() + 2));
        assert!(Short::start(&kwin, "b", Some(&journal)).is_err());
        assert!(kwin.names().is_empty() && second.left().is_empty());

        journal.close();
        kwin.mute_after.set(None);
        assert!(Short::start(&kwin, "late", Some(&journal)).is_err());
        assert!(kwin.names().is_empty());
    }

    #[test]
    fn what_a_cut_off_start_left_is_removed() {
        let kwin = Fake::default();
        for name in ["x", "x-placeholder0", "x-placeholder16", "other"] {
            kwin.load(name).unwrap();
        }
        remove(&kwin, "x").unwrap();
        assert_eq!(kwin.names(), ["other"]);
        // Without an answer it is sent all the same.
        kwin.mute_after.set(Some(0));
        kwin.list.borrow_mut().push(("x".into(), 5));
        assert!(remove(&kwin, "x").is_err());
        assert_eq!(kwin.names(), ["other"]);
    }

    #[test]
    fn numbers_from_the_introspection() {
        let xml = r#"<node><interface name="org.kde.kwin.Scripting"/>
            <node name="Script1"/><node name="Script12"/><node name="Other"/></node>"#;
        assert_eq!(script_numbers(xml), [1, 12]);
        assert!(script_numbers("").is_empty());
    }
}
