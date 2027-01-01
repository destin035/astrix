// A point-to-point Ethernet jack. A cable survives a board reset; RX frames do not.
use super::Serial;
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
};
static TOPOLOGY: Mutex<()> = Mutex::new(());
static NEXT: AtomicU64 = AtomicU64::new(0);
pub(crate) struct Jack {
    pub mac: [u8; 6],
    serial: Weak<Serial>,
    peer: Mutex<Option<Weak<Jack>>>,
    queue: Mutex<VecDeque<Vec<u8>>>,
    pub ready: AtomicBool,
    pub mode: AtomicU8,
    advertise: AtomicU8,
    power: AtomicBool,
}
impl Jack {
    pub fn new(serial: &Arc<Serial>) -> Arc<Self> {
        // 02 is locally administered and unicast. Reserve adjacent addresses for the two LANs.
        let id = NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        Arc::new(Self {
            mac: [2, id[3], id[4], id[5], id[6], id[7]],
            serial: Arc::downgrade(serial),
            peer: Mutex::default(),
            queue: Mutex::default(),
            ready: false.into(),
            mode: 0.into(),
            advertise: 0x2f.into(),
            power: true.into(),
        })
    }
    fn opposite(&self) -> Option<Arc<Self>> {
        self.peer.lock().unwrap().as_ref().and_then(Weak::upgrade)
    }
    fn wake(&self) {
        if let Some(s) = self.serial.upgrade() {
            s.signal()
        }
    }
    fn carrier(&self, mode: u8) {
        if self.mode.swap(mode, Ordering::AcqRel) != mode {
            if mode == 0 {
                let mut q = self.queue.lock().unwrap();
                q.clear();
                self.ready.store(false, Ordering::Release);
            }
            self.wake()
        }
    }
    pub fn partner(&self) -> u8 {
        self.opposite()
            .map_or(0, |p| p.advertise.load(Ordering::Acquire))
    }
    fn refresh(&self) {
        let common = self
            .opposite()
            .filter(|p| p.power.load(Ordering::Acquire) && self.power.load(Ordering::Acquire))
            .map_or(0, |p| {
                p.advertise.load(Ordering::Acquire) & self.advertise.load(Ordering::Acquire)
            });
        self.carrier(if common == 0 {
            0
        } else {
            8 - common.leading_zeros() as u8
        })
    }
    fn refresh_pair(&self) {
        self.refresh();
        if let Some(p) = self.opposite() {
            p.refresh()
        }
    }
    pub fn advertise(&self, modes: u8) {
        let _guard = TOPOLOGY.lock().unwrap();
        if self.advertise.swap(modes, Ordering::AcqRel) != modes {
            self.refresh_pair()
        }
    }
    pub fn powered(&self, on: bool) {
        let _guard = TOPOLOGY.lock().unwrap();
        self.power.store(on, Ordering::Release);
        self.refresh_pair()
    }
    // Control-plane calls are serialized by the daemon's registry lock.
    pub fn connect(a: &Arc<Self>, b: &Arc<Self>) -> io::Result<()> {
        let _guard = TOPOLOGY.lock().unwrap();
        if Arc::ptr_eq(a, b) {
            return Err(io::Error::other("cannot connect a port to itself"));
        }
        if a.opposite().is_some() || b.opposite().is_some() {
            return Err(io::Error::other("port is already connected"));
        }
        *a.peer.lock().unwrap() = Some(Arc::downgrade(b));
        *b.peer.lock().unwrap() = Some(Arc::downgrade(a));
        a.refresh();
        b.refresh();
        Ok(())
    }
    pub fn disconnect(&self) -> bool {
        let _guard = TOPOLOGY.lock().unwrap();
        let peer = self.peer.lock().unwrap().take().and_then(|w| w.upgrade());
        self.carrier(0);
        if let Some(p) = peer {
            *p.peer.lock().unwrap() = None;
            p.carrier(0);
            true
        } else {
            false
        }
    }
    pub fn transmit(&self, frame: Vec<u8>) {
        if self.mode.load(Ordering::Acquire) != 0
            && let Some(p) = self.opposite()
        {
            let mut q = p.queue.lock().unwrap();
            if p.mode.load(Ordering::Acquire) != 0
                && p.opposite()
                    .is_some_and(|back| std::ptr::eq(back.as_ref(), self))
                && q.len() < 256
            {
                q.push_back(frame);
                let wake = !p.ready.swap(true, Ordering::AcqRel);
                drop(q);
                if wake {
                    p.wake()
                }
            }
        }
    }
    pub fn receive(&self) -> Option<Vec<u8>> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        let mut q = self.queue.lock().unwrap();
        let f = q.pop_front();
        if q.is_empty() {
            self.ready.store(false, Ordering::Release)
        }
        f
    }
}
