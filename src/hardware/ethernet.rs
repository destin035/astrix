// A point-to-point Ethernet jack. A cable survives a board reset; RX frames do not.
use super::{
    execution::Events,
    queue::{self, Receiver, Sender},
};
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
// Metadata is an arithmetic sum of an exact byte range, not a claim that a
// packet is valid. A consumer still validates its own headers and pseudo-header.
#[derive(Default, Clone, Copy)]
pub(super) struct PartialSum {
    pub start: usize,
    pub len: usize,
    pub value: u32,
}
// TSO segments have private protocol headers and an immutable view into one
// DMA snapshot. The sender may reuse its guest descriptors immediately.
pub(super) struct Payload {
    pub packet: Arc<Vec<u8>>,
    pub start: usize,
    pub end: usize,
}
impl Payload {
    pub fn bytes(&self) -> &[u8] {
        &self.packet[self.start..self.end]
    }
}
// The last segment carries the reusable backing handle. Its producer checks
// uniqueness before modifying it; wire drops and link changes need no rendezvous.
pub(super) enum Spare {
    Bytes(Vec<u8>),
    Packet(Arc<Vec<u8>>),
}
pub(super) struct Frame {
    pub bytes: Vec<u8>,
    pub sum: PartialSum,
    pub payload: Option<Payload>,
}
impl Frame {
    pub fn len(&self) -> usize {
        self.bytes.len() + self.payload.as_ref().map_or(0, |p| p.end - p.start)
    }
    pub fn return_buffers(self, mut give: impl FnMut(Spare)) {
        give(Spare::Bytes(self.bytes));
        if let Some(t) = self.payload
            && t.end == t.packet.len()
        {
            give(Spare::Packet(t.packet));
        }
    }
    pub fn flatten(&mut self) {
        if let Some(t) = self.payload.take() {
            self.bytes.extend_from_slice(t.bytes())
        }
    }
}
pub(super) type Frames = VecDeque<Frame>;
struct Ends {
    tx: Sender<Frame, 256>,
    rx: Receiver<Frame, 256>,
    give: Sender<Spare, 256>,
    take: Receiver<Spare, 256>,
    remote: Arc<Events>,
}
pub(super) struct Port {
    jack: Arc<Jack>,
    generation: u64,
    ends: Option<Ends>,
}
impl Port {
    pub fn new(jack: Arc<Jack>) -> Self {
        Self {
            jack,
            generation: u64::MAX,
            ends: None,
        }
    }
    fn refresh(&mut self) {
        let g = self.jack.generation.load(Ordering::Acquire);
        if g != self.generation {
            let mut pending = self.jack.attach.lock().unwrap();
            // A newer cable can be installed while we wait for this lock.
            self.generation = self.jack.generation.load(Ordering::Acquire);
            self.ends = pending.take();
        }
    }
    pub fn ready(&self) -> bool {
        self.generation != self.jack.generation.load(Ordering::Acquire)
            || self.ends.as_ref().is_some_and(|e| e.rx.ready())
    }
    pub fn transmit_batch(&mut self, frames: &mut Frames) {
        self.refresh();
        if let Some(e) = &mut self.ends
            && e.tx.send_batch(frames) != 0
        {
            e.remote.notify()
        }
        frames.clear(); // physical FIFO overrun or disconnected wire
    }
    // Only empty owned storage travels back across the cable; no guest mapping
    // or descriptor outlives its DMA. Recycling is best-effort and never wakes
    // a peer or delays a frame when the return lane is full.
    pub fn reclaim(&mut self, mut take: impl FnMut(Spare)) {
        self.refresh();
        if let Some(e) = &mut self.ends {
            e.take.drain(256, &mut take);
        }
    }
    pub fn give_back(&mut self, buffers: &mut VecDeque<Spare>) {
        if let Some(e) = &mut self.ends {
            e.give.send_batch(buffers);
        }
        buffers.clear();
    }
    pub fn receive_batch(&mut self, out: &mut Frames) {
        self.refresh();
        if let Some(e) = &mut self.ends {
            e.rx.drain(64, |f| out.push_back(f))
        }
    }
}
impl std::ops::Deref for Port {
    type Target = Jack;
    fn deref(&self) -> &Jack {
        &self.jack
    }
}
impl Drop for Port {
    fn drop(&mut self) {
        let mut pending = self.jack.attach.lock().unwrap();
        if self.generation == self.jack.generation.load(Ordering::Acquire) && pending.is_none() {
            *pending = self.ends.take();
        }
    }
}
pub(crate) struct Jack {
    pub mac: [u8; 6],
    pub(super) events: Arc<Events>,

    peer: Mutex<Option<Weak<Jack>>>,
    attach: Mutex<Option<Ends>>,
    generation: AtomicU64,
    pub mode: AtomicU8,
    advertise: AtomicU8,
    power: AtomicBool,
}
impl Jack {
    pub(super) fn new(events: Arc<Events>) -> Arc<Self> {
        // 02 is locally administered and unicast. Reserve adjacent addresses for the two LANs.
        let id = NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        Arc::new(Self {
            mac: [2, id[3], id[4], id[5], id[6], id[7]],
            events,

            peer: Mutex::default(),
            attach: Mutex::default(),
            generation: 0.into(),
            mode: 0.into(),
            advertise: 0x2f.into(),
            power: true.into(),
        })
    }
    fn opposite(&self) -> Option<Arc<Self>> {
        self.peer.lock().unwrap().as_ref().and_then(Weak::upgrade)
    }
    fn wake(&self) {
        self.events.notify()
    }
    fn install(&self, ends: Option<Ends>, mode: u8) {
        let mut dst = self.attach.lock().unwrap();
        *dst = ends;
        self.mode.store(mode, Ordering::Release);
        self.generation.fetch_add(1, Ordering::Release);
        drop(dst);
        self.wake()
    }
    pub fn partner(&self) -> u8 {
        self.opposite()
            .map_or(0, |p| p.advertise.load(Ordering::Acquire))
    }
    fn refresh_pair(&self) {
        let Some(p) = self.opposite() else { return };
        let common = if self.power.load(Ordering::Acquire) && p.power.load(Ordering::Acquire) {
            self.advertise.load(Ordering::Acquire) & p.advertise.load(Ordering::Acquire)
        } else {
            0
        };
        let mode = if common == 0 {
            0
        } else {
            8 - common.leading_zeros() as u8
        };
        let old = self.mode.load(Ordering::Acquire);
        if old == mode {
            return;
        }
        if mode == 0 {
            self.install(None, 0);
            p.install(None, 0);
        } else if old == 0 {
            let (ab, ba_rx) = queue::channel();
            let (ba, ab_rx) = queue::channel();
            let (give_a, take_b) = queue::channel();
            let (give_b, take_a) = queue::channel();
            self.install(
                Some(Ends {
                    tx: ab,
                    give: give_a,
                    take: take_a,
                    rx: ab_rx,
                    remote: p.events.clone(),
                }),
                mode,
            );
            p.install(
                Some(Ends {
                    tx: ba,
                    give: give_b,
                    take: take_b,
                    rx: ba_rx,
                    remote: self.events.clone(),
                }),
                mode,
            );
        } else {
            self.mode.store(mode, Ordering::Release);
            p.mode.store(mode, Ordering::Release);
            self.wake();
            p.wake()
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
        a.refresh_pair();
        Ok(())
    }
    pub fn disconnect(&self) -> bool {
        let _guard = TOPOLOGY.lock().unwrap();
        let peer = self.peer.lock().unwrap().take().and_then(|w| w.upgrade());
        self.install(None, 0);
        if let Some(p) = peer {
            *p.peer.lock().unwrap() = None;
            p.install(None, 0);
            true
        } else {
            false
        }
    }
}
