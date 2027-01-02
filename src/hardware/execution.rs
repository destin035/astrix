mod io;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub(super) enum Class {
    Hart,
    Device,
    Media,
}
pub(super) enum Next {
    Ready,
    Idle,
    At(Instant),
}
type Job = Arc<Actor>;
#[derive(Default)]
struct Mailbox {
    jobs: VecDeque<Job>,
    deadlines: BTreeMap<(Instant, u64), Weak<Actor>>,
    thread: Option<thread::Thread>,
    sleeping_until: Option<Instant>,
}
#[derive(Default)]
#[repr(align(64))]
struct Worker {
    load: AtomicUsize,
    earlier_alarm: AtomicBool,
    mail: Mutex<Mailbox>,
}
struct Executor {
    workers: Box<[Worker]>,
    next: AtomicUsize,
}
impl Executor {
    fn get() -> &'static Self {
        static CPU: OnceLock<Executor> = OnceLock::new();
        CPU.get_or_init(|| Self {
            workers: (0..thread::available_parallelism().map_or(1, usize::from))
                .map(|_| Worker::default())
                .collect(),
            next: 0.into(),
        })
    }
    fn home(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % self.workers.len()
    }
    fn submit(&'static self, home: usize, j: Job) {
        let mut w = &self.workers[home];
        if w.load.load(Ordering::Relaxed) > 1
            && let Some(other) = self
                .workers
                .iter()
                .find(|w| w.load.load(Ordering::Relaxed) == 0)
        {
            w = other;
        }
        let mut m = w.mail.lock().unwrap();
        m.jobs.push_back(j);
        w.load.fetch_add(1, Ordering::Release);
        w.ensure_thread(&mut m);
        let wake = m.sleeping_until.take().and_then(|_| m.thread.clone());
        drop(m);
        if let Some(t) = wake {
            t.unpark();
        }
    }
}
impl Worker {
    fn ensure_thread(&'static self, m: &mut Mailbox) {
        if m.thread.is_none() {
            m.thread = Some(
                thread::Builder::new()
                    .name("astrix-cpu".into())
                    .stack_size(1024 * 1024)
                    .spawn(move || self.run())
                    .expect("simulation worker")
                    .thread()
                    .clone(),
            );
        }
    }
    fn run(&self) {
        precise_timers();
        let mut last_io_burst = None;
        let mut m = self.mail.lock().unwrap();
        loop {
            // A hart parks on its executor, which owns both its mailbox and
            // its hardware alarm. A timer expiry needs no inter-thread relay.
            if let Some((&(t, _), _)) = m.deadlines.first_key_value()
                && t <= Instant::now()
            {
                let (_, a) = m.deadlines.pop_first().unwrap();
                drop(m);
                if let Some(a) = a.upgrade() {
                    a.notify();
                }
                m = self.mail.lock().unwrap();
                continue;
            }
            if let Some(j) = m.jobs.pop_front() {
                let due = m.deadlines.first_key_value().map(|(k, _)| k.0);
                self.earlier_alarm.store(false, Ordering::Release);
                drop(m);
                j.run(self, due, &mut last_io_burst);
                self.load.fetch_sub(1, Ordering::AcqRel);
                m = self.mail.lock().unwrap();
                continue;
            }
            let retire = Duration::from_secs(2);
            let now = Instant::now();
            let idle = m.deadlines.is_empty();
            let until = m
                .deadlines
                .first_key_value()
                .map_or(now + retire, |(k, _)| k.0);
            m.sleeping_until = Some(until);
            drop(m);
            // The parker's single permit covers publication before park().
            // Producers clear sleeping_until before waking; bursts coalesce.
            thread::park_timeout(until.saturating_duration_since(now));
            m = self.mail.lock().unwrap();
            m.sleeping_until = None;
            if idle && m.jobs.is_empty() && m.deadlines.is_empty() && Instant::now() >= until {
                m.thread = None;
                return;
            }
        }
    }
}
fn precise_timers() {
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    unsafe {
        prctl(29, 1usize, 0usize, 0usize, 0usize);
    }
}

#[derive(Default)]
pub(super) struct Events {
    io: OnceLock<io::Registration>,
    target: Mutex<Weak<Actor>>,
    pending: AtomicBool,
    armed: AtomicBool,
}
impl Events {
    pub fn notify(&self) {
        if let Some(io) = self.io.get() {
            io.notify();
            return;
        }
        // While the owner is polling, this is only an atomic handoff. The cold
        // path upgrades a lifetime-safe handle only for a genuinely sleeping lane.
        if !self.pending.swap(true, Ordering::SeqCst)
            && self.armed.swap(false, Ordering::SeqCst)
            && let Some(a) = self.target.lock().unwrap().upgrade()
        {
            a.notify()
        }
    }
}
const IDLE: u8 = 0;
const QUEUED: u8 = 1;
const RUNNING: u8 = 2;
const AGAIN: u8 = 3;
const CLOSED: u8 = 4;
type Poll = Box<dyn FnMut() -> Next + Send>;
struct Actor {
    signal: Arc<Events>,
    id: u64,
    state: AtomicU8,
    home: usize,
    poll: Mutex<Option<Poll>>,
    alarm: Mutex<Option<Instant>>,
}
pub(super) struct Lane(Arc<Actor>);
impl Lane {
    pub fn new(
        class: Class,
        events: &Arc<Events>,
        poll: impl FnMut() -> Next + Send + 'static,
    ) -> Self {
        static IDS: AtomicU64 = AtomicU64::new(1);
        let a = Arc::new(Actor {
            signal: events.clone(),
            id: IDS.fetch_add(1, Ordering::Relaxed),
            state: AtomicU8::new(IDLE),
            home: if matches!(class, Class::Hart) {
                Executor::get().home()
            } else {
                0
            },
            poll: Mutex::new(Some(Box::new(poll))),
            alarm: Mutex::default(),
        });
        if !matches!(class, Class::Hart) {
            events
                .io
                .get_or_init(|| io::Registration::new(matches!(class, Class::Media)))
                .bind(&a);
        } else {
            *events.target.lock().unwrap() = Arc::downgrade(&a);
            a.notify();
        }
        Self(a)
    }
    pub fn stop(&self) {
        let a = &self.0;
        a.state.swap(CLOSED, Ordering::AcqRel);
        a.poll.lock().unwrap().take();
        if a.signal.io.get().is_none() {
            a.timer(None);
        }
    }
}
impl Drop for Lane {
    fn drop(&mut self) {
        self.stop()
    }
}
impl Actor {
    fn queue(self: &Arc<Self>) {
        Executor::get().submit(self.home, self.clone());
    }
    fn notify(self: &Arc<Self>) {
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let next = match state {
                IDLE => QUEUED,
                RUNNING => AGAIN,
                _ => return,
            };
            match self
                .state
                .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if next == QUEUED {
                        self.queue()
                    }
                    return;
                }
                Err(n) => state = n,
            }
        }
    }
    fn timer(self: &Arc<Self>, at: Option<Instant>) {
        let mut old = self.alarm.lock().unwrap();
        let at = if self.state.load(Ordering::Acquire) == CLOSED {
            None
        } else {
            at
        };
        if old.is_none() && at.is_none() {
            return;
        }
        let w = &Executor::get().workers[self.home];
        let mut m = w.mail.lock().unwrap();
        let first = m.deadlines.first_key_value().map(|(k, _)| k.0);
        if let Some(x) = old.take() {
            m.deadlines.remove(&(x, self.id));
        }
        if let Some(x) = at {
            *old = Some(x);
            m.deadlines.insert((x, self.id), Arc::downgrade(self));
            if first.is_none_or(|t| x < t) {
                w.earlier_alarm.store(true, Ordering::Release);
            }
            // A busy home worker may have spilled the runnable job elsewhere.
            w.ensure_thread(&mut m);
        }
        let wake = m.sleeping_until.is_some_and(|sleep| {
            m.deadlines.first_key_value().map_or_else(
                || sleep.saturating_duration_since(Instant::now()) > Duration::from_secs(2),
                |(k, _)| k.0 < sleep,
            )
        });
        let t = if wake {
            m.sleeping_until = None;
            m.thread.clone()
        } else {
            None
        };
        drop(m);
        if let Some(t) = t {
            t.unpark();
        }
    }
    fn run(
        self: Arc<Self>,
        worker: &Worker,
        due: Option<Instant>,
        last_io_burst: &mut Option<(u64, Instant)>,
    ) {
        if self
            .state
            .compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.signal.armed.store(false, Ordering::SeqCst);
        let mut poll = self.poll.lock().unwrap();
        let Some(p) = poll.as_mut() else { return };
        // Stay with a hot hardware unit briefly. A doorbell/interrupt can then
        // immediately be consumed without going through the kernel scheduler.
        // The quiet and fairness deadlines bound both spinning and monopolization.

        let mut active = false;
        let next = 'burst: loop {
            active |= self.signal.pending.swap(false, Ordering::SeqCst);
            let next = p();
            if worker.load.load(Ordering::Relaxed) > 1
                || worker.earlier_alarm.load(Ordering::Acquire)
                || due.is_some_and(|t| t <= Instant::now())
                || self.state.load(Ordering::Acquire) == CLOSED
            {
                break next;
            }
            if matches!(next, Next::Ready) {
                active = true;
                continue;
            }
            // A periodic guest timer on an otherwise quiescent Linux board
            // should not turn every virtual tick into a host busy-wait.
            if !active {
                break next;
            }
            let now = Instant::now();
            // Allow one short device round trip after an external event.
            // Only a series of closely spaced events extends the handoff.
            // A competing hart or hardware deadline always ends it; pure
            // timer wakes on an idle guest do not enter this wait.
            let hot = last_io_burst.is_some_and(|(id, last)| {
                id == self.id && now.duration_since(last) <= Duration::from_micros(850)
            });
            *last_io_burst = Some((self.id, now));
            let until = now + Duration::from_micros(if hot { 440 } else { 240 });
            loop {
                if self.signal.pending.load(Ordering::Acquire) {
                    continue 'burst;
                }
                if self.state.load(Ordering::Acquire) == AGAIN
                    && self
                        .state
                        .compare_exchange(AGAIN, RUNNING, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                {
                    continue 'burst;
                }
                let now = Instant::now();
                if matches!(next,Next::At(t) if t<=now) {
                    continue 'burst;
                }
                if now >= until
                    || worker.load.load(Ordering::Relaxed) > 1
                    || worker.earlier_alarm.load(Ordering::Acquire)
                    || due.is_some_and(|t| t <= now)
                    || self.state.load(Ordering::Relaxed) == CLOSED
                {
                    break 'burst next;
                }
                std::hint::spin_loop()
            }
        };
        if !matches!(next, Next::Ready) {
            self.signal.armed.store(true, Ordering::SeqCst);
            // Publish sleeping before the final pending check: whichever side
            // wins the race is responsible for one (and only one) runnable job.
            if self.signal.pending.load(Ordering::SeqCst)
                && self.signal.armed.swap(false, Ordering::SeqCst)
            {
                self.notify();
            }
        }
        drop(poll);
        self.timer(if let Next::At(t) = next {
            Some(t)
        } else {
            None
        });
        let mut s = self.state.load(Ordering::Acquire);
        loop {
            if s == CLOSED {
                return;
            }
            let next = if s == AGAIN || matches!(next, Next::Ready) {
                QUEUED
            } else {
                IDLE
            };
            match self
                .state
                .compare_exchange_weak(s, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if next == QUEUED {
                        self.queue()
                    }
                    return;
                }
                Err(v) => s = v,
            }
        }
    }
}
// One operation in flight per media controller. The device is the sole
// producer; a register reset may instead claim the result to drain without DMA.
pub(super) struct Work<T> {
    slot: Mutex<Completion<T>>,
    ready: AtomicBool,
    completed: Condvar,
}
struct Completion<T> {
    value: Option<thread::Result<T>>,
    waiting: bool,
}
impl<T> Default for Work<T> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(Completion {
                value: None,
                waiting: false,
            }),
            ready: false.into(),
            completed: Condvar::new(),
        }
    }
}
impl<T> Work<T> {
    pub fn perform(&self, f: impl FnOnce() -> T) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let mut slot = self.slot.lock().unwrap();
        debug_assert!(slot.value.is_none());
        slot.value = Some(result);
        let wake = std::mem::take(&mut slot.waiting);
        self.ready.store(true, Ordering::Release);
        drop(slot);
        // In normal operation the media lane consumes its own result on
        // return. Only a concurrent controller reset might actually be asleep.
        if wake {
            self.completed.notify_one();
        }
    }
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
    pub fn finish(&self) -> T {
        let mut v = self.slot.lock().unwrap();
        while v.value.is_none() {
            v.waiting = true;
            v = self.completed.wait(v).unwrap();
        }
        let r = v.value.take().unwrap();
        self.ready.store(false, Ordering::Release);
        drop(v);
        r.unwrap_or_else(|e| std::panic::resume_unwind(e))
    }
}
