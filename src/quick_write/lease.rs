//! `--ax-lease`: keep the desktop's accessibility switch (`IsEnabled`) on while
//! this process runs, through cu-atspi's lease. Qt apps only answer while it is
//! on. The lease remembers who turned it on, never touches it while a screen
//! reader runs, and is given back by the next lease or doctor call when this
//! process was killed.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use cu_atspi::Outcome;

/// How long the start waits for the answer.
const WAIT: Duration = Duration::from_millis(1000);

pub struct Lease {
    thread: Option<JoinHandle<()>>,
    /// The switch is on because of a lease (this one or a joined one).
    pub taken: bool,
}

impl Lease {
    pub fn take() -> Self {
        let (tx, rx) = mpsc::channel();
        let work = move || {
            let taken = match cu_atspi::blocking::enable(std::process::id()) {
                Ok(Outcome::Ok(r)) => r.changed || r.reason.as_deref() == Some("joined"),
                Ok(Outcome::Unavailable(u)) => {
                    super::log(format!("accessibility lease: {}", u.hint));
                    false
                }
                Err(e) => {
                    super::log(format!("accessibility lease: {}", e.0));
                    false
                }
            };
            let _ = tx.send(taken);
        };
        let thread = std::thread::Builder::new()
            .name("ax-lease".into())
            .spawn(work)
            .inspect_err(|e| super::log(format!("accessibility lease: {e}")))
            .ok();
        // No answer yet: it is most likely being switched on right now.
        let taken = match rx.recv_timeout(WAIT) {
            Ok(taken) => taken,
            Err(e) => e == mpsc::RecvTimeoutError::Timeout,
        };
        Self { thread, taken }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Give back only what was taken: wait for a lease still in progress
        // (both calls have their own time limits).
        let _ = thread.join();
        if let Err(e) = cu_atspi::blocking::restore(std::process::id()) {
            super::log(format!("giving the accessibility lease back: {}", e.0));
        }
    }
}
