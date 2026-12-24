//! The guard: a second, tiny process that outlives a killed `quick-write`.
//!
//! kglobalaccel keeps shortcuts whose program is gone. A `quick-write` that is
//! killed while a card is up would leave Escape, Return and Tab dead in every
//! app, and a hold key like F8 at any time. The guard waits for the end of its
//! stdin, which the kernel closes with the last breath of `quick-write`, and then
//! removes whatever is left. Until then it reads the names of the KWin scripts
//! that are loaded for a moment ([`Journal`]).
//!
//! Both hold one lock file per app id. A new `quick-write` waits for it, so an
//! old guard can never remove what a successor just added.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::hold_keys;
use super::swallow::{Kga, component};
use super::windows::{unload_script, unload_short};
use crate::abort_watch::connect_bounded;
use crate::kwin_script::{Journal, left_open};

const LOCK_WAIT: Duration = Duration::from_millis(2500);
const TRIES: u32 = 20;
const PAUSE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct GuardArgs {
    #[arg(long)]
    pub app_id: String,
    /// The `quick-write` process, for its accessibility lease.
    #[arg(long)]
    pub pid: u32,
}

/// One `quick-write` per app id, its guard included.
pub fn lock(app_id: &str) -> Result<File> {
    let dir = crate::util::runtime_base().join("claude-quick-write");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).context("runtime directory");
        }
        _ => {}
    }
    let name = app_id.replace(
        |c: char| !(c.is_ascii_alphanumeric() || ".-_".contains(c)),
        "_",
    );
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(format!("{name}.lock")))
        .context("lock file")?;
    let until = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "Quick write already runs in another Claude profile. Run \
                     claude-desktop --create-profile=NAME to give this profile its own."
                )
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("lock file"),
        }
    }
}

type Spawn = Box<dyn Fn(&File) -> Result<Child> + Send>;

pub struct Guard {
    child: Option<Child>,
    /// This process's own hold on the lock: it does not depend on the guard.
    held: File,
    spawn: Spawn,
    /// Owns the guard's stdin.
    journal: Journal,
}

impl Guard {
    pub fn start(app_id: &str, journal: Journal) -> Result<Self> {
        let app_id = app_id.to_owned();
        Self::with(
            lock(&app_id)?,
            Box::new(move |held| {
                let start = |program: &str| {
                    Command::new(program)
                        .arg0("kwin-portal-bridge")
                        .arg("quick-write-guard")
                        .args(["--app-id", &app_id])
                        .args(["--pid", &std::process::id().to_string()])
                        .stdin(Stdio::piped())
                        // Not written to: this is how the guard holds the lock too.
                        .stdout(Stdio::from(held.try_clone()?))
                        .spawn()
                };
                in_memory()
                    // The child opens it before the descriptor closes.
                    .and_then(|f| start(&format!("/proc/self/fd/{}", f.as_raw_fd())))
                    // A system can forbid programs in memory.
                    .inspect_err(|e| super::log(format!("no guard in memory: {e}")))
                    // Not `current_exe()`: after a package update that names a file
                    // that is gone. This link leads to the running program.
                    .or_else(|_| start("/proc/self/exe"))
                    .context("the guard process")
            }),
            journal,
        )
    }

    fn with(held: File, spawn: Spawn, journal: Journal) -> Result<Self> {
        let mut guard = Self {
            child: None,
            held,
            spawn,
            journal,
        };
        guard.replace()?;
        Ok(guard)
    }

    fn replace(&mut self) -> Result<()> {
        self.child = None;
        let mut c = (self.spawn)(&self.held)?;
        self.journal
            .open(c.stdin.take().context("the guard has no stdin")?);
        self.child = Some(c);
        Ok(())
    }

    /// Called regularly: a guard that was killed is replaced. `true`: that
    /// happened now.
    pub fn check(&mut self) -> bool {
        if let Some(c) = &mut self.child
            && matches!(c.try_wait(), Ok(None))
        {
            return false;
        }
        self.replace()
            .inspect_err(|e| super::log(format!("guard: {e:#}")))
            .is_ok()
    }

    /// The clean-up is done: let the guard check it and wait for it.
    pub fn finish(mut self) {
        self.journal.close();
        let Some(mut c) = self.child.take() else {
            return;
        };
        let until = Instant::now() + Duration::from_millis(1500);
        while matches!(c.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

const NAME: &std::ffi::CStr = c"kwin-portal-bri";

/// This program as an anonymous file: in an AppImage the file system the program
/// is on goes away with the app, and a page that is only read then kills the
/// process.
fn in_memory() -> std::io::Result<File> {
    // SAFETY: a valid name; the result is checked.
    let fd = unsafe { libc::memfd_create(NAME.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor nobody else owns.
    let mut to = unsafe { File::from_raw_fd(fd) };
    std::io::copy(&mut File::open("/proc/self/exe")?, &mut to)?;
    Ok(to)
}

impl Drop for Guard {
    fn drop(&mut self) {
        // The guard works from here on.
        self.journal.close();
    }
}

/// Remove everything that a `quick-write` of this app id can leave in KWin and
/// kglobalaccel, the keys first.
fn clean(args: &GuardArgs, short: &BTreeSet<String>) -> Result<()> {
    let remove = |component| -> Result<()> {
        let kga = connect_bounded().map_err(|e| anyhow::anyhow!("{e}"))?;
        Kga::new(kga, component).clear()
    };
    let keys = remove(component(&args.app_id));
    let holds = remove(hold_keys::component(&args.app_id));
    let conn = connect_bounded().map_err(|e| anyhow::anyhow!("{e}"))?;
    let script = unload_script(&conn, &args.app_id);
    keys.and(holds).and(script).and(unload_short(&conn, short))
}

/// Keys first: without them Return and Escape are dead everywhere, and an
/// accessibility service that hangs takes seconds. The lease comes after the
/// first attempt, whatever became of that.
fn clean_up(mut clean: impl FnMut() -> Result<()>, lease: impl FnOnce(), pause: Duration) -> bool {
    let mut lease = Some(lease);
    for _ in 0..TRIES {
        let done = clean();
        if let Some(give_back) = lease.take() {
            give_back();
        }
        match done {
            Ok(()) => return true,
            Err(e) => super::log(format!("guard: {e:#}")),
        }
        std::thread::sleep(pause);
    }
    false
}

/// `quick-write-guard`.
pub fn run(args: &GuardArgs) -> ExitCode {
    // Else the process is called like the descriptor's number.
    // SAFETY: a name with its end.
    unsafe { libc::prctl(libc::PR_SET_NAME, NAME.as_ptr()) };
    // Ctrl+C in a terminal or the end of the login reach this process too; its
    // work starts exactly then.
    for s in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: SIG_IGN is a valid disposition for these signals.
        unsafe { libc::signal(s, libc::SIG_IGN) };
    }
    let short = left_open(std::io::stdin().lock());
    // Only a killed process still has a lease here.
    let lease = || {
        if let Err(e) = cu_atspi::blocking::restore(args.pid) {
            super::log(format!("guard: accessibility lease: {}", e.0));
        }
    };
    if clean_up(|| clean(args, &short), lease, PAUSE) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A guard that only waits for its stdin, like the real one.
    fn stand_in(held: &File) -> Result<Child> {
        Ok(Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(held.try_clone()?))
            .spawn()?)
    }

    #[test]
    fn a_dead_guard_is_replaced_and_the_lock_never_opens() {
        let id = format!("test.guard.{}", std::process::id());
        let journal = Journal::default();
        let mut g = Guard::with(lock(&id).unwrap(), Box::new(stand_in), journal).unwrap();
        assert!(!g.check(), "alive");
        let c = g.child.as_mut().unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
        // Only this process holds it now, and it does.
        assert!(lock(&id).is_err());
        assert!(g.check(), "replaced");
        assert!(!g.check());
        // This process is gone, the guard still cleans up: also locked.
        g.held = File::open("/dev/null").unwrap();
        assert!(lock(&id).is_err());
        let mut child = g.child.take().unwrap();
        // Also without `finish`, on an early way out.
        drop(g);
        child.wait().unwrap();
        lock(&id).unwrap();
    }

    #[test]
    fn the_keys_come_before_the_lease_and_the_lease_only_once() {
        let steps = std::cell::RefCell::new(Vec::new());
        let clean = || {
            steps.borrow_mut().push("keys");
            if steps.borrow().len() < 4 {
                bail!("not yet");
            }
            Ok(())
        };
        let lease = || steps.borrow_mut().push("lease");
        assert!(clean_up(clean, lease, Duration::ZERO));
        assert_eq!(*steps.borrow(), ["keys", "lease", "keys", "keys"]);
    }

    #[test]
    fn one_per_app_id() {
        let id = format!("test.app/{}", std::process::id());
        let first = lock(&id).unwrap();
        let other = lock(&format!("{id}-work")).unwrap();
        let started = Instant::now();
        let e = lock(&id).unwrap_err();
        assert!(started.elapsed() >= LOCK_WAIT, "waits for a guard");
        assert!(e.to_string().contains("--create-profile"), "{e:#}");
        // The guard's copy keeps it.
        let copy = first.try_clone().unwrap();
        drop(first);
        assert!(lock(&id).is_err());
        drop(copy);
        lock(&id).unwrap();
        drop(other);
    }
}
