use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};
/// Independent bus masters arbitrate only on the stripe containing the atomic
/// operand, not on the entire board. Host addresses select the same stripe in
/// translated code and DMA. The reservation tag itself is a guest address.
pub(super) const STRIPES: usize = 64;
#[repr(C, align(64))]
struct Gate(AtomicU32);
#[repr(C, align(64))]
pub(super) struct Monitor {
    gates: [Gate; STRIPES],
    pub tag: AtomicU64,
}
impl Default for Monitor {
    fn default() -> Self {
        Self {
            gates: std::array::from_fn(|_| Gate(0.into())),
            tag: u64::MAX.into(),
        }
    }
}
pub(super) struct Guard<'a>(&'a AtomicU32);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.store(0, Release)
    }
}
impl Monitor {
    pub fn enter(&self, host: u64) -> Guard<'_> {
        let gate = &self.gates[(host as usize >> 12) & (STRIPES - 1)].0;
        while gate.compare_exchange_weak(0, 1, Acquire, Relaxed).is_err() {
            while gate.load(Relaxed) != 0 {
                std::hint::spin_loop()
            }
        }
        Guard(gate)
    }
    pub fn invalidate(&self, p: u64, n: usize) {
        let t = self.tag.load(Relaxed);
        if t != u64::MAX {
            let a = t & !1;
            let w = if t & 1 == 0 { 4 } else { 8 };
            if a < p + n as u64 && p < a + w {
                let _ = self.tag.compare_exchange(t, u64::MAX, Relaxed, Relaxed);
            }
        }
    }
}
