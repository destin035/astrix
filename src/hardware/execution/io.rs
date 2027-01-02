// Independent, non-blocking device lanes share a polling worker. Producers
// publish bits, not work objects: multiple doorbells for one lane coalesce.
use super::{Actor, CLOSED, Next, precise_timers};
use std::{
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::*},
    },
    thread,
    time::{Duration, Instant},
};
// One ready word covers a small cohort. Only active cohorts are on a worker;
// cold VMs do not add a recurring scan, timer or dedicated host thread.
const WIDTH: usize = 6;
struct Group {
    slots: Mutex<[Weak<Actor>; WIDTH]>,
    used: AtomicU64,
    version: AtomicU64,
    ready: AtomicU64,
    admitted: AtomicBool,
    worker: &'static IoWorker,
}
#[derive(Default)]
struct Inbox {
    groups: Vec<Arc<Group>>,
    thread: Option<thread::Thread>,
}
#[repr(align(64))]
struct IoWorker {
    name: &'static str,
    inbox: Mutex<Inbox>,
    idle: AtomicBool,
    ingress: AtomicBool,
}
impl IoWorker {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            inbox: Mutex::default(),
            idle: AtomicBool::new(false),
            ingress: false.into(),
        }
    }
}
struct Active {
    group: Arc<Group>,
    due: [Option<Instant>; WIDTH],
    last: Instant,
    again: u64,
    timers: u64,
    epoch: u64,
    owners: [Weak<Actor>; WIDTH],
}
pub(super) struct Registration {
    group: Arc<Group>,
    bit: usize,
}
impl Registration {
    pub fn new(media: bool) -> Self {
        static MEDIA_GROUPS: OnceLock<Mutex<Vec<Weak<Group>>>> = OnceLock::new();
        static MEDIA_WORKERS: OnceLock<Vec<IoWorker>> = OnceLock::new();
        static MEDIA_NEXT: AtomicU64 = AtomicU64::new(0);
        static GROUPS: OnceLock<Mutex<Vec<Weak<Group>>>> = OnceLock::new();
        static WORKERS: OnceLock<Vec<IoWorker>> = OnceLock::new();
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let groups = if media { &MEDIA_GROUPS } else { &GROUPS };
        let mut groups = groups.get_or_init(Default::default).lock().unwrap();
        groups.retain(|g| g.strong_count() > 0);
        if let Some((group, bit)) = groups.iter().filter_map(Weak::upgrade).find_map(|g| {
            let used = g.used.load(Relaxed);
            let bit = used.trailing_ones() as usize;
            if bit >= if media { 1 } else { WIDTH } {
                return None;
            }
            g.used.fetch_or(1 << bit, Relaxed);
            Some((g, bit))
        }) {
            return Self { group, bit };
        }
        let workers = if media { &MEDIA_WORKERS } else { &WORKERS };
        let pool = workers.get_or_init(|| {
            (0..thread::available_parallelism().map_or(1, usize::from))
                .map(|_| {
                    IoWorker::new(if media {
                        "astrix-media"
                    } else {
                        "astrix-device"
                    })
                })
                .collect()
        });
        let worker = &pool
            [(if media { &MEDIA_NEXT } else { &NEXT }).fetch_add(1, Relaxed) as usize % pool.len()];
        let group = Arc::new(Group {
            slots: Mutex::new(std::array::from_fn(|_| Weak::new())),
            used: 1.into(),
            version: 1.into(),
            ready: 0.into(),
            admitted: false.into(),
            worker,
        });
        groups.push(Arc::downgrade(&group));
        Self { group, bit: 0 }
    }
    pub fn bind(&self, actor: &Arc<Actor>) {
        self.group.slots.lock().unwrap()[self.bit] = Arc::downgrade(actor);
        self.group.version.fetch_add(1, Release);
        self.notify()
    }
    pub fn notify(&self) {
        let mask = 1 << self.bit;
        if self.group.ready.fetch_or(mask, SeqCst) & mask == 0 {
            self.group.signal()
        }
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.group.slots.lock().unwrap()[self.bit] = Weak::new();
        self.group.version.fetch_add(1, Release);
        self.group.used.fetch_and(!(1 << self.bit), Release);
        self.notify();
    }
}
impl Group {
    fn signal(self: &Arc<Self>) {
        let w = self.worker;
        // Coalesce publications into the word while this group is hot.
        // On a cold admission the inbox mutex also protects thread retirement.
        if !self.admitted.load(SeqCst) && !self.admitted.swap(true, SeqCst) {
            let mut m = w.inbox.lock().unwrap();
            m.groups.push(self.clone());
            // Publication and the sleeping worker's final ingress check are in
            // the same total order as idle. They cannot both miss one another.
            w.ingress.store(true, SeqCst);
            if m.thread.is_none() {
                m.thread = Some(
                    thread::Builder::new()
                        .name(w.name.into())
                        .stack_size(1 << 20)
                        .spawn(move || w.run())
                        .expect("device worker")
                        .thread()
                        .clone(),
                );
            }
        }

        if w.idle.load(SeqCst) && w.idle.swap(false, SeqCst) {
            let t = w.inbox.lock().unwrap().thread.clone();
            if let Some(t) = t {
                t.unpark();
            }
        }
    }
}
impl IoWorker {
    fn run(&self) {
        precise_timers();
        let grace = Duration::from_micros(450);
        // A runnable CPU or an overslept host timer must not stretch the
        // emulated transfer clock. Coarse sleep first, spin only in the short
        // tail preceding an actual deadline; never service an early interrupt.
        let precision = Duration::from_micros(64);
        let mut active = Vec::<Active>::new();
        let mut last = Instant::now();
        self.idle.store(false, SeqCst);
        loop {
            if self.ingress.load(Acquire) {
                let mut m = self.inbox.lock().unwrap();
                active.extend(m.groups.drain(..).map(|group| Active {
                    group,
                    due: [None; WIDTH],
                    last: Instant::now(),
                    again: 0,
                    timers: 0,
                    epoch: 0,
                    owners: std::array::from_fn(|_| Weak::new()),
                }));
                self.ingress.store(false, Release);
            }
            let now = Instant::now();
            let mut earliest = None;
            let mut runnable = false;
            let mut i = 0;
            while i < active.len() {
                let x = &mut active[i];
                let g = &x.group;
                // Taking ready first pairs with bind/rebind's release. A later
                // producer leaves its bit pending for the next pass.
                let mut bits = std::mem::take(&mut x.again);
                if g.ready.load(Acquire) != 0 {
                    bits |= g.ready.swap(0, SeqCst);
                }
                let version = g.version.load(Acquire);
                if x.epoch != version {
                    let slots = g.slots.lock().unwrap();
                    for (i, new) in slots.iter().enumerate() {
                        if !Weak::ptr_eq(&x.owners[i], new) {
                            x.due[i] = None;
                            x.timers &= !(1 << i);
                        }
                    }
                    x.owners = slots.clone();
                    x.epoch = version;
                }
                // Only parked-on-deadline slots participate in clock checks.
                let mut timers = x.timers;
                while timers != 0 {
                    let slot = timers.trailing_zeros() as usize;
                    timers &= timers - 1;
                    if x.due[slot].is_some_and(|t| t <= now) {
                        bits |= 1 << slot;
                    }
                }
                if bits != 0 {
                    last = now;
                    x.last = now;
                }
                while bits != 0 {
                    let slot = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    x.due[slot] = None;
                    x.timers &= !(1 << slot);
                    let a = x.owners[slot].upgrade();
                    let Some(a) = a else { continue };
                    let mut p = a.poll.lock().unwrap();
                    if a.state.load(Acquire) == CLOSED {
                        continue;
                    }
                    if let Some(p) = p.as_mut() {
                        match p() {
                            Next::Ready => {
                                // This worker alone owns its immediate continuation.
                                x.again |= 1 << slot;
                            }
                            Next::At(t) => {
                                x.due[slot] = Some(t);
                                x.timers |= 1 << slot;
                            }
                            Next::Idle => {}
                        }
                    }
                }
                let mut timers = x.timers;
                while timers != 0 {
                    let slot = timers.trailing_zeros() as usize;
                    timers &= timers - 1;
                    let t = x.due[slot].unwrap();
                    earliest = Some(earliest.map_or(t, |e: Instant| e.min(t)));
                }
                runnable |= x.again != 0;
                if x.again == 0 && x.timers == 0 && now.saturating_duration_since(x.last) >= grace {
                    let g = active.swap_remove(i).group;
                    g.admitted.store(false, SeqCst);
                    if g.ready.load(SeqCst) != 0 {
                        g.signal();
                    }
                } else {
                    i += 1
                }
            }
            if runnable || (!active.is_empty() && now.saturating_duration_since(last) < grace) {
                std::hint::spin_loop();
                continue;
            }
            if earliest.is_some_and(|t| t.saturating_duration_since(now) <= precision) {
                std::hint::spin_loop();
                continue;
            }
            // Publish the parked state before checking ready bits. unpark()
            // carries one permit across the check-to-sleep window, so the
            // producer need not enter a second mutex/condition-variable race.
            self.idle.store(true, SeqCst);
            if !self.ingress.load(SeqCst) && !active.iter().any(|x| x.group.ready.load(SeqCst) != 0)
            {
                let until = earliest.map_or(now + Duration::from_secs(2), |t| {
                    t.checked_sub(precision).unwrap_or(t)
                });
                thread::park_timeout(until.saturating_duration_since(Instant::now()));
                if active.is_empty() && Instant::now() >= until {
                    let mut m = self.inbox.lock().unwrap();
                    if m.groups.is_empty() {
                        self.idle.store(false, SeqCst);
                        m.thread = None;
                        return;
                    }
                }
            }
            self.idle.store(false, SeqCst);
        }
    }
}
