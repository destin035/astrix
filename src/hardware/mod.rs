mod bison;
mod igb;
trait DmaMemory {
    type Fault;
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Self::Fault>;
    fn write(&mut self, addr: u64, data: &[u8]) -> Result<(), Self::Fault>;
    fn source(&self, addr: u64, len: usize) -> Result<&[u8], Self::Fault>;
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
    thread::JoinHandle,
    time::Duration,
};

const HISTORY: usize = 64 * 1024;
#[derive(Default)]
struct Lines {
    rx: VecDeque<u8>,
    history: VecDeque<u8>,
    end: u64,
    input_seq: u64,
}
#[derive(Default)]
pub(crate) struct Serial {
    lines: Mutex<Lines>,
    changed: Condvar,
    stopped: AtomicBool,
    published_input: AtomicU64,
}
impl Serial {
    fn signal(&self) {
        self.send(&[])
    }
    pub fn send(&self, bytes: &[u8]) {
        let mut q = self.lines.lock().unwrap();
        let n = (4096 - q.rx.len()).min(bytes.len());
        q.rx.extend(&bytes[..n]);
        q.input_seq = q.input_seq.wrapping_add(1);
        self.published_input.store(q.input_seq, Ordering::Release);
        self.changed.notify_all();
    }
    fn exchange(
        &self,
        tx: &mut Vec<u8>,
        rx: &mut VecDeque<u8>,
        capacity: usize,
        drained: &mut u64,
    ) -> u64 {
        // Most hart boundaries have no serial traffic. The producer publishes
        // only after enqueueing under the same lock used by the sleep predicate.
        let seq = self.published_input.load(Ordering::Acquire);
        if tx.is_empty() && (*drained == seq || rx.len() >= capacity) {
            return seq;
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
            self.changed.notify_all();
        }
        let take = capacity.saturating_sub(rx.len()).min(q.rx.len());
        rx.extend(q.rx.drain(..take));
        if q.rx.is_empty() {
            *drained = q.input_seq;
        }
        q.input_seq
    }
    pub fn read(&self, cursor: &mut u64) -> Vec<u8> {
        let q = self.lines.lock().unwrap();
        let first = q.end - q.history.len() as u64;
        *cursor = (*cursor).max(first);
        let bytes = q
            .history
            .iter()
            .skip((*cursor - first) as usize)
            .take(4096)
            .copied()
            .collect::<Vec<_>>();
        *cursor += bytes.len() as u64;
        bytes
    }
    pub fn closed(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub fn wait_output(&self, pos: u64) {
        let q = self.lines.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(q, Duration::from_millis(100), |q| {
                q.end == pos && !self.closed()
            })
            .unwrap();
    }
    fn idle(&self, sequence: u64, timeout: Duration) {
        let q = self.lines.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(q, timeout, |q| q.input_seq == sequence && !self.closed())
            .unwrap();
    }
    fn wait_closed(&self) {
        let q = self.lines.lock().unwrap();
        drop(self.changed.wait_while(q, |_| !self.closed()).unwrap());
    }
    fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        let _g = self.lines.lock().unwrap();
        self.changed.notify_all();
    }
}
pub(crate) struct Server {
    pub serial: Arc<Serial>,
    pub ports: [Arc<ethernet::Jack>; 2],
    thread: Option<JoinHandle<()>>,
}
impl Server {
    pub fn new(image: Arc<BootImage>) -> io::Result<Self> {
        let serial = Arc::new(Serial::default());
        let ports = std::array::from_fn(|_| ethernet::Jack::new(&serial));
        let thread = bison::start(image, serial.clone(), ports.clone())?;
        Ok(Self {
            ports,
            serial,
            thread: Some(thread),
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.serial.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
