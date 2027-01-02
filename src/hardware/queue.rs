//! Bounded, single-producer/single-consumer ownership transfer between hardware units.
use std::{
    cell::UnsafeCell,
    collections::VecDeque,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[repr(align(64))]
struct Cursor(AtomicUsize);
struct Queue<T, const N: usize> {
    head: Cursor,
    tail: Cursor,
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
}
// Only the unique Sender writes slots; only the unique Receiver takes them.
// A release-published cursor hands ownership to the other side.
unsafe impl<T: Send, const N: usize> Sync for Queue<T, N> {}
pub(super) struct Sender<T, const N: usize> {
    queue: Arc<Queue<T, N>>,
    written: usize,
    consumed: usize,
}
pub(super) struct Receiver<T, const N: usize> {
    queue: Arc<Queue<T, N>>,
    produced: usize,
}
pub(super) fn channel<T, const N: usize>() -> (Sender<T, N>, Receiver<T, N>) {
    assert!(N.is_power_of_two());
    let q = Arc::new(Queue {
        head: Cursor(0.into()),
        tail: Cursor(0.into()),
        slots: (0..N)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect(),
    });
    (
        Sender {
            queue: q.clone(),
            written: 0,
            consumed: 0,
        },
        Receiver {
            queue: q,
            produced: 0,
        },
    )
}
impl<T, const N: usize> Drop for Queue<T, N> {
    fn drop(&mut self) {
        let mut h = *self.head.0.get_mut();
        let t = *self.tail.0.get_mut();
        while h != t {
            unsafe { self.slots[h & (N - 1)].get_mut().assume_init_drop() };
            h = h.wrapping_add(1);
        }
    }
}
impl<T, const N: usize> Sender<T, N> {
    // The producer owns its write cursor. The peer's last publication
    // remains sufficient until this batch would exhaust the observed space.
    fn available(&mut self, wanted: usize) -> (usize, usize) {
        let w = self.written;
        if N - w.wrapping_sub(self.consumed) < wanted {
            self.consumed = self.queue.head.0.load(Ordering::Acquire);
        }
        (w, N - w.wrapping_sub(self.consumed))
    }
    fn publish(&mut self, w: usize) {
        self.written = w;
        self.queue.tail.0.store(w, Ordering::Release);
    }
    pub fn send(&mut self, v: T) -> Result<(), T> {
        let (w, space) = self.available(1);
        if space == 0 {
            return Err(v);
        }
        unsafe { (*self.queue.slots[w & (N - 1)].get()).write(v) };
        self.publish(w.wrapping_add(1));
        Ok(())
    }
    pub fn send_batch(&mut self, src: &mut VecDeque<T>) -> usize {
        let (w, space) = self.available(src.len());
        let n = space.min(src.len());
        for (i, v) in src.drain(..n).enumerate() {
            unsafe { (*self.queue.slots[w.wrapping_add(i) & (N - 1)].get()).write(v) };
        }
        if n != 0 {
            self.publish(w.wrapping_add(n));
        }
        n
    }
}
impl<T, const N: usize> Receiver<T, N> {
    pub fn ready(&self) -> bool {
        let h = self.queue.head.0.load(Ordering::Relaxed);
        h != self.produced || h != self.queue.tail.0.load(Ordering::Acquire)
    }
    pub fn drain(&mut self, limit: usize, mut f: impl FnMut(T)) {
        let q = &self.queue;
        let h = q.head.0.load(Ordering::Relaxed);
        if self.produced.wrapping_sub(h) < limit {
            self.produced = q.tail.0.load(Ordering::Acquire);
        }
        let n = self.produced.wrapping_sub(h).min(limit);
        if n == 0 {
            return;
        }
        // Publish consumed slots once, including if the callback unwinds.
        struct Consumed<'a>(&'a AtomicUsize, usize);
        impl Drop for Consumed<'_> {
            fn drop(&mut self) {
                self.0.store(self.1, Ordering::Release)
            }
        }
        let mut used = Consumed(&q.head.0, h);
        for _ in 0..n {
            let v = unsafe { (*q.slots[used.1 & (N - 1)].get()).assume_init_read() };
            used.1 = used.1.wrapping_add(1);
            f(v)
        }
    }
}
