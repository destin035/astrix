mod bison;
mod execution;
mod igb;
mod queue;
mod reservation;
trait DmaMemory {
    type Fault;
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Self::Fault>;
    fn read_append(&self, addr: u64, n: usize, out: &mut Vec<u8>) -> Result<(), Self::Fault>;
    fn write_pair(&mut self, addr: u64, head: &[u8], tail: &[u8]) -> Result<(), Self::Fault>;
    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), Self::Fault>;
}
pub(crate) mod ethernet;
mod riscv;
pub(crate) use bison::BootImage;
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

const HISTORY: usize = 64 * 1024;
#[derive(Default)]
struct Lines {
    rx: VecDeque<u8>,
    history: VecDeque<u8>,
    end: u64,
    input_seq: u64,
    waiting: bool,
}
pub(crate) struct Serial {
    lines: Mutex<Lines>,
    changed: Condvar,
    stopped: AtomicBool,
    published_input: AtomicU64,
    events: Arc<execution::Events>,
}
impl Serial {
    fn new(events: Arc<execution::Events>) -> Self {
        Self {
            events,
            lines: Mutex::default(),
            changed: Condvar::new(),
            stopped: false.into(),
            published_input: 0.into(),
        }
    }
    pub fn send(&self, bytes: &[u8]) {
        let mut q = self.lines.lock().unwrap();
        let n = (4096 - q.rx.len()).min(bytes.len());
        q.rx.extend(&bytes[..n]);
        q.input_seq = q.input_seq.wrapping_add(1);
        self.published_input.store(q.input_seq, Ordering::Release);
        drop(q);
        self.events.notify();
    }
    fn exchange(
        &self,
        tx: &mut Vec<u8>,
        rx: &mut VecDeque<u8>,
        capacity: usize,
        drained: &mut u64,
    ) {
        // Most hart boundaries have no serial traffic. The producer publishes
        // only after enqueueing. The hart wake generation is independent of UART output.
        let seq = self.published_input.load(Ordering::Acquire);
        if tx.is_empty() && (*drained == seq || rx.len() >= capacity) {
            return;
        }
        let mut q = self.lines.lock().unwrap();
        if !tx.is_empty() {
            q.end += tx.len() as u64;
            if tx.len() >= HISTORY {
                q.history.clear();
                q.history.extend(&tx[tx.len() - HISTORY..]);
            } else {
                let drop = (q.history.len() + tx.len()).saturating_sub(HISTORY);
                q.history.drain(..drop);
                q.history.extend(&*tx);
            }
            tx.clear();
            self.wake_readers(&mut q);
        }
        let take = capacity.saturating_sub(rx.len()).min(q.rx.len());
        rx.extend(q.rx.drain(..take));
        if q.rx.is_empty() {
            *drained = q.input_seq;
        }
    }
    // A reader waits on the same predicate used to publish output, detach or
    // close. Silent consoles do not need a periodic timer or receive buffer allocation.
    pub fn read_output(&self, cursor: &mut u64, out: &mut [u8], detached: &AtomicBool) -> usize {
        let mut q = self.lines.lock().unwrap();
        while q.end == *cursor && !self.closed() && !detached.load(Ordering::Acquire) {
            q.waiting = true;
            q = self.changed.wait(q).unwrap();
        }
        if self.closed() || detached.load(Ordering::Acquire) {
            return 0;
        }
        let first = q.end - q.history.len() as u64;
        *cursor = (*cursor).max(first);
        let offset = (*cursor - first) as usize;
        let (a, b) = q.history.as_slices();
        let b = &b[offset.saturating_sub(a.len())..];
        let a = &a[offset.min(a.len())..];
        let n = a.len().min(out.len());
        let m = b.len().min(out.len() - n);
        out[..n].copy_from_slice(&a[..n]);
        out[n..n + m].copy_from_slice(&b[..m]);
        *cursor += (n + m) as u64;
        n + m
    }
    pub fn closed(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn wake_readers(&self, q: &mut Lines) {
        // All listeners are broadcast together. Until one arms itself again,
        // extra UART output need not issue another kernel wakeup.
        if std::mem::take(&mut q.waiting) {
            self.changed.notify_all();
        }
    }
    pub fn detach_reader(&self, detached: &AtomicBool) {
        let mut q = self.lines.lock().unwrap();
        detached.store(true, Ordering::Release);
        self.wake_readers(&mut q);
    }
    fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        self.events.notify();
        self.wake_readers(&mut self.lines.lock().unwrap());
    }
}
pub(crate) struct Server {
    pub serial: Arc<Serial>,
    pub ports: [Arc<ethernet::Jack>; 2],
    lane: execution::Lane,
}
impl Server {
    pub fn new(image: Arc<BootImage>) -> io::Result<Self> {
        let events = Arc::new(execution::Events::default());
        let serial = Arc::new(Serial::new(events.clone()));
        let ports =
            std::array::from_fn(|_| ethernet::Jack::new(Arc::new(execution::Events::default())));
        let lane = bison::start(image, serial.clone(), ports.clone(), events)?;
        Ok(Self {
            ports,
            serial,
            lane,
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.serial.close();
        self.lane.stop();
    }
}
