//! Window work that waits for KWin: focus, placing the card, loading the
//! script again. On a thread of its own and in the order it was asked for, so
//! that a KWin that hangs cannot hold up `swallow-off`, `quit` or the end of
//! the app.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use super::proto::{self, Event, WireRect};
use super::windows::{HudMatch, Win, Windows};
use super::{Out, log};

/// The app gave up on an answer after 2 s: doing it later would only surprise.
const MAX_AGE: Duration = Duration::from_millis(1900);
/// How long `focus` waits for a card that was only just shown.
const HUD_WAIT: Duration = Duration::from_millis(500);
/// How often the script is looked after.
const LOOK: Duration = Duration::from_secs(5);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const HUD_POLL: Duration = Duration::from_millis(30);
/// How long the end waits for the work that is under way.
const STOP_WAIT: Duration = Duration::from_millis(2000);

/// Where the card belongs while it is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub owner: Option<u64>,
    pub rect: Option<WireRect>,
}

pub enum Job {
    /// With the request to answer, or because the card's window appeared.
    Place(Placement, Option<(Value, Instant)>),
    Focus(u64, Value, Instant),
    FocusHud(Value, Instant),
    /// KWin was restarted.
    LoadScript,
}

/// What the thread needs from KWin.
pub trait Desktop: Windows {
    fn place(&self, hud: &HudMatch, own_pid: u32, p: Placement) -> Result<()>;
    /// Give the card the keyboard. Nothing else may: the loaded script takes
    /// it away from a card that got it by itself.
    fn focus_card(&self, id: u64) -> Result<()>;
}

pub struct Desk<D: Desktop> {
    pub windows: Arc<D>,
    pub hud: HudMatch,
    pub own_pid: u32,
    pub out: Out,
    /// Loads the script when it is not there.
    pub ensure_script: Box<dyn Fn() -> Result<()> + Send>,
    /// Removes it again, when it was loaded while [`Handle::stop`] waited.
    pub unload_script: Box<dyn Fn() + Send>,
}

/// The running thread.
pub struct Handle {
    jobs: Sender<Job>,
    stop: Arc<AtomicBool>,
    done: Receiver<()>,
}

impl Handle {
    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    /// No more work, above all no more loading of the script. `false`: KWin
    /// holds the thread up; it removes a script that it still loads.
    pub fn stop(&self) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes it up.
        self.send(Job::LoadScript);
        self.done.recv_timeout(STOP_WAIT) != Err(RecvTimeoutError::Timeout)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl<D: Desktop + 'static> Desk<D> {
    pub fn start(self) -> std::io::Result<Handle> {
        let (tx, rx) = mpsc::channel::<Job>();
        let (done_tx, done) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new()
            .name("windows".into())
            .spawn(move || {
                self.work(&rx, &stopped);
                let _ = done_tx.send(());
                for job in rx {
                    self.refuse(job);
                }
            })?;
        Ok(Handle {
            jobs: tx,
            stop,
            done,
        })
    }

    fn work(&self, rx: &Receiver<Job>, stopped: &AtomicBool) {
        // When to look after the script, and the pause after a failure.
        let (mut look, mut pause) = (Instant::now() + LOOK, FIRST_PAUSE);
        loop {
            let job = rx.recv_timeout(look.saturating_duration_since(Instant::now()));
            if stopped.load(Ordering::SeqCst) {
                if let Ok(job) = job {
                    self.refuse(job);
                }
                return;
            }
            match job {
                Ok(Job::LoadScript) => look = Instant::now(),
                Ok(job) => self.run(job),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if Instant::now() < look {
                continue;
            }
            let loaded = (self.ensure_script)();
            if stopped.load(Ordering::SeqCst) {
                (self.unload_script)();
                return;
            }
            match loaded {
                Ok(()) => (look, pause) = (Instant::now() + LOOK, FIRST_PAUSE),
                Err(e) => {
                    log(format!("the KWin script: {e:#}"));
                    look = Instant::now() + pause;
                    pause = (pause * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    /// Every request is answered.
    fn refuse(&self, job: Job) {
        if let Job::Place(_, Some((id, _))) | Job::Focus(_, id, _) | Job::FocusHud(id, _) = job {
            self.out
                .respond(&id, Err(anyhow!("Quick write is not active")));
        }
    }

    fn run(&self, job: Job) {
        match job {
            Job::Place(p, request) => {
                if let Some((id, at)) = &request
                    && at.elapsed() > MAX_AGE
                {
                    return self.out.respond(id, Err(anyhow!("too late")));
                }
                let done = self.windows.place(&self.hud, self.own_pid, p);
                match (request, done) {
                    (Some((id, _)), r) => self.out.respond(&id, r.map(|()| proto::empty())),
                    (None, Err(e)) => self.out.event(&Event::Error {
                        msg: format!("placing the card: {e:#}"),
                    }),
                    (None, Ok(())) => {}
                }
            }
            Job::Focus(w, id, at) => {
                let r = self.focus(at, || self.windows.focus(w));
                self.out.respond(&id, r);
            }
            Job::FocusHud(id, at) => {
                let r = self.focus(at, || self.windows.focus_card(self.wait_for_hud()?));
                self.out.respond(&id, r);
            }
            Job::LoadScript => {}
        }
    }

    fn focus(&self, at: Instant, give: impl FnOnce() -> Result<()>) -> Result<Value> {
        if at.elapsed() > MAX_AGE {
            bail!("too late");
        }
        give()?;
        Ok(proto::empty())
    }

    /// The card may be asked for before its window exists.
    fn wait_for_hud(&self) -> Result<u64> {
        let until = Instant::now() + HUD_WAIT;
        loop {
            let is_hud = |w: &Win| self.hud.is_hud(w, self.own_pid);
            if let Some(w) = self.windows.list()?.into_iter().find(is_hud) {
                return Ok(w.id);
            }
            if Instant::now() >= until {
                return Err(anyhow!("the card has no window"));
            }
            std::thread::sleep(HUD_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A KWin whose card appears at the `appears`-th question.
    #[derive(Default)]
    struct Fake {
        asked: AtomicU32,
        appears: u32,
        slow: Duration,
        focused: Mutex<Vec<u64>>,
    }

    fn card() -> Win {
        Win {
            id: 9,
            pid: Some(7),
            app_id: "a.b".into(),
            instance: None,
            title: "card".into(),
            rect: None,
            content: None,
            scale: 1.0,
        }
    }

    impl Windows for Fake {
        fn focused(&self) -> Result<Option<Win>> {
            Ok(None)
        }
        fn list(&self) -> Result<Vec<Win>> {
            let n = self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(if n >= self.appears {
                vec![card()]
            } else {
                Vec::new()
            })
        }
        fn focus(&self, id: u64) -> Result<()> {
            std::thread::sleep(self.slow);
            self.focused.lock().unwrap().push(id);
            Ok(())
        }
    }

    impl Desktop for Fake {
        fn place(&self, _: &HudMatch, _: u32, _: Placement) -> Result<()> {
            Ok(())
        }
        fn focus_card(&self, id: u64) -> Result<()> {
            self.focus(id)
        }
    }

    type Loader = Box<dyn Fn() -> Result<()> + Send>;

    fn desk(fake: Arc<Fake>, ensure_script: Loader) -> (Handle, mpsc::Receiver<Value>) {
        let (out, rx) = Out::for_tests();
        let desk = Desk {
            windows: fake,
            hud: HudMatch {
                app_id: "a.b".into(),
                title: "card".into(),
            },
            own_pid: 7,
            out,
            ensure_script,
            unload_script: Box::new(|| {}),
        };
        (desk.start().unwrap(), rx)
    }

    #[test]
    fn a_card_that_appears_late_still_gets_the_focus() {
        let fake = Arc::new(Fake {
            appears: 3,
            ..Fake::default()
        });
        let (tx, rx) = desk(fake.clone(), Box::new(|| Ok(())));
        tx.send(Job::FocusHud(1.into(), Instant::now()));
        let v = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(*fake.focused.lock().unwrap(), [9]);
        // No card at all: an answer in time, and no focus.
        let none = Arc::new(Fake {
            appears: u32::MAX,
            ..Fake::default()
        });
        let (tx, rx) = desk(none.clone(), Box::new(|| Ok(())));
        tx.send(Job::FocusHud(1.into(), Instant::now()));
        let v = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(v["ok"], false);
        assert!(none.focused.lock().unwrap().is_empty());
    }

    #[test]
    fn a_focus_that_nobody_waits_for_is_not_done() {
        let fake = Arc::new(Fake {
            slow: Duration::from_millis(100),
            ..Fake::default()
        });
        let (tx, rx) = desk(fake.clone(), Box::new(|| Ok(())));
        let old = Instant::now().checked_sub(MAX_AGE).unwrap();
        tx.send(Job::Focus(1, 1.into(), Instant::now()));
        tx.send(Job::Focus(2, 2.into(), old));
        for ok in [true, false] {
            let v = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(v["ok"], ok, "{v}");
        }
        assert_eq!(*fake.focused.lock().unwrap(), [1]);
    }

    #[test]
    fn the_script_is_loaded_until_it_works() {
        let tries = Arc::new(AtomicU32::new(0));
        let count = tries.clone();
        let load: Loader = Box::new(move || {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                bail!("not yet");
            }
            Ok(())
        });
        let (tx, rx) = desk(Arc::default(), load);
        tx.send(Job::LoadScript);
        // Other work goes on meanwhile.
        tx.send(Job::Focus(1, 1.into(), Instant::now()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap()["ok"], true);
        std::thread::sleep(Duration::from_millis(1400));
        assert_eq!(tries.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_stopped_desk_loads_nothing_and_answers_everything() {
        // The script is being loaded when the end comes: it is removed again.
        let steps = Arc::new(Mutex::new(Vec::new()));
        let (load, unload) = (steps.clone(), steps.clone());
        let (out, rx) = Out::for_tests();
        let desk = Desk {
            windows: Arc::new(Fake::default()),
            hud: HudMatch {
                app_id: "a.b".into(),
                title: "card".into(),
            },
            own_pid: 7,
            out,
            ensure_script: Box::new(move || {
                std::thread::sleep(Duration::from_millis(200));
                load.lock().unwrap().push("load");
                Ok(())
            }),
            unload_script: Box::new(move || unload.lock().unwrap().push("unload")),
        }
        .start()
        .unwrap();
        desk.send(Job::LoadScript);
        std::thread::sleep(Duration::from_millis(50));
        desk.send(Job::Focus(1, 1.into(), Instant::now()));
        assert!(desk.stop());
        assert_eq!(*steps.lock().unwrap(), ["load", "unload"]);
        desk.send(Job::Focus(1, 2.into(), Instant::now()));
        for id in [1, 2] {
            let v = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!((&v["id"], &v["ok"]), (&id.into(), &false.into()), "{v}");
        }
        assert_eq!(steps.lock().unwrap().len(), 2);
    }
}
