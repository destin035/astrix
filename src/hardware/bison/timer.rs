use super::*;

// The comparator drives a level, just like the other interrupt sources.
// Only programming and actual edges need to synchronize with the device lane.
#[derive(Clone, Copy)]
struct Clock {
    start: Instant,
    offset: u64,
    compare: u64,
}
impl Clock {
    fn ticks(&self, now: Instant) -> u64 {
        let d = now.duration_since(self.start);
        d.as_secs()
            .wrapping_mul(10_000_000)
            .wrapping_add(u64::from(d.subsec_nanos() / 100))
            .wrapping_add(self.offset)
    }
    fn edge(&self, now: Instant) -> (bool, Option<Instant>) {
        let t = self.ticks(now);
        let high = t >= self.compare;
        // On rollover a nonzero comparator deasserts MTIP. Preserve the
        // fractional tick when translating a guest edge to a host deadline.
        let ticks = if high {
            0u64.wrapping_sub(t)
        } else {
            self.compare - t
        };
        let phase = now.duration_since(self.start).subsec_nanos() % 100;
        let due = ticks
            .checked_mul(100)
            .filter(|&ns| ns != 0)
            .and_then(|ns| now.checked_add(Duration::from_nanos(ns - u64::from(phase))));
        (high, due)
    }
}
struct Comparator {
    clock: Mutex<Clock>,
    line: AtomicBool,
}
pub(super) struct Timer {
    clock: Clock,
    comparator: Arc<Comparator>,
    update: Arc<Events>,
    _lane: Lane,
}
impl Timer {
    pub fn new(hart: Arc<Events>) -> Self {
        let clock = Clock {
            start: Instant::now(),
            offset: 0,
            compare: u64::MAX,
        };
        let comparator = Arc::new(Comparator {
            clock: Mutex::new(clock),
            line: false.into(),
        });
        let update = Arc::new(Events::default());
        let pin = comparator.clone();
        let lane = Lane::new(Class::Device, &update, move || {
            let c = pin.clock.lock().unwrap();
            let (high, due) = c.edge(Instant::now());
            let rise = !pin.line.swap(high, Ordering::Release) && high;
            drop(c);
            if rise {
                hart.notify();
            }
            due.map_or(Next::Idle, Next::At)
        });
        Self {
            clock,
            comparator,
            update,
            _lane: lane,
        }
    }
    pub fn time(&self) -> u64 {
        self.clock.ticks(Instant::now())
    }
    pub fn compare(&self) -> u64 {
        self.clock.compare
    }
    pub fn program(&mut self, time: bool, value: u64) {
        let mut clock = self.comparator.clock.lock().unwrap();
        let now = Instant::now();
        if time {
            self.clock.offset = self
                .clock
                .offset
                .wrapping_add(value.wrapping_sub(self.clock.ticks(now)));
        } else {
            self.clock.compare = value;
        }
        *clock = self.clock;
        self.comparator.line.store(
            self.clock.ticks(now) >= self.clock.compare,
            Ordering::Release,
        );
        drop(clock);
        self.update.notify();
    }
    pub fn pending(&self) -> bool {
        self.comparator.line.load(Ordering::Acquire)
    }
    pub fn pending_at(&self, now: Instant) -> bool {
        let high = self.clock.ticks(now) >= self.clock.compare;
        if high != self.pending() {
            // Help a delayed device worker without racing a new edge.
            let c = self.comparator.clock.lock().unwrap();
            let high = c.ticks(Instant::now()) >= c.compare;
            self.comparator.line.store(high, Ordering::Release);
            return high;
        }
        high
    }
}
