use super::{RAM, RAM_SIZE};
use std::{
    ffi::c_void,
    io,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering},
};
unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}
use crate::hardware::reservation::Monitor;
// Guest DDR is shared bus storage, not a Rust byte slice. The JIT issues naturally
// aligned x86 loads/stores; Rust accesses aligned atomic words. Partial writes
// preserve neighbouring bytes, including stores performed by another bus master.
pub(super) struct Ram {
    ptr: NonNull<AtomicU64>,
    pub monitor: Monitor,
}
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}
impl Ram {
    pub fn new() -> io::Result<Self> {
        let p = unsafe { mmap(std::ptr::null_mut(), RAM_SIZE, 3, 0x22, -1, 0) };
        if p as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: NonNull::new(p.cast()).unwrap(),
            monitor: Monitor::default(),
        })
    }
    pub fn base(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }
    #[inline]
    fn word(&self, i: usize) -> &AtomicU64 {
        debug_assert!(i < RAM_SIZE);
        unsafe { &*self.ptr.as_ptr().add(i >> 3) }
    }
    #[inline]
    pub fn load(&self, i: usize, n: u8) -> u64 {
        let x = self.word(i).load(Ordering::Relaxed) >> ((i & 7) * 8);
        x & (u64::MAX >> (64 - u32::from(n) * 8))
    }
    #[inline]
    fn merge(&self, i: usize, n: usize, x: u64) {
        let w = self.word(i);
        if n == 8 {
            w.store(x, Ordering::Release);
        } else {
            let shift = (i & 7) * 8;
            let mask = (u64::MAX >> (64 - n * 8)) << shift;
            let x = (x << shift) & mask;
            let _ = w.try_update(Ordering::Release, Ordering::Relaxed, |old| {
                Some((old & !mask) | x)
            });
        }
    }
    #[inline]
    pub fn store(&self, i: usize, n: u8, x: u64) {
        self.merge(i, n as usize, x)
    }
    pub fn snapshot(&self, mut i: usize, mut out: &mut [u8]) {
        if i & 7 != 0 && !out.is_empty() {
            let n = (8 - (i & 7)).min(out.len());
            let v = self.word(i).load(Ordering::Acquire) >> ((i & 7) * 8);
            out[..n].copy_from_slice(&v.to_le_bytes()[..n]);
            i += n;
            out = &mut out[n..];
        }
        let (words, tail) = out.as_chunks_mut::<8>();
        for w in words {
            *w = self.word(i).load(Ordering::Acquire).to_le_bytes();
            i += 8;
        }
        if !tail.is_empty() {
            tail.copy_from_slice(&self.word(i).load(Ordering::Acquire).to_le_bytes()[..tail.len()]);
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[inline]
    unsafe fn transfer(src: *const u8, dst: *mut u8, len: usize) {
        // Streaming bus transfer; no Rust byte reference is formed to guest
        // memory. MMIO status/descriptors still use naturally aligned beats.
        unsafe {
            core::arch::asm!("rep movsb",inout("rsi") src=>_,inout("rdi") dst=>_,inout("rcx")len=>_,options(nostack,preserves_flags));
        }
    }
    pub fn dma_read(&self, i: usize, out: &mut [u8]) {
        #[cfg(target_arch = "x86_64")]
        if out.len() >= 64 {
            unsafe {
                Self::transfer(
                    self.ptr.as_ptr().cast::<u8>().add(i),
                    out.as_mut_ptr(),
                    out.len(),
                );
            }
            return;
        }
        self.snapshot(i, out);
    }
    pub fn dma_append(&self, i: usize, n: usize, out: &mut Vec<u8>) {
        let start = out.len();
        #[cfg(target_arch = "x86_64")]
        if n >= 64 {
            out.reserve(n);
            // The full guest range has been validated; rep movsb initializes
            // exactly n bytes of spare capacity before they become Vec contents.
            unsafe {
                Self::transfer(
                    self.ptr.as_ptr().cast::<u8>().add(i),
                    out.spare_capacity_mut().as_mut_ptr().cast(),
                    n,
                );
                out.set_len(start + n)
            }
            return;
        }
        out.resize(start + n, 0);
        self.snapshot(i, &mut out[start..]);
    }
    pub fn dma_write(&self, i: usize, bytes: &[u8]) {
        self.dma_write_pair(i, bytes, &[])
    }
    pub fn dma_write_pair(&self, mut i: usize, mut head: &[u8], mut tail: &[u8]) {
        while !head.is_empty() || !tail.is_empty() {
            let n = (4096 - (i & 4095)).min(head.len() + tail.len());
            let _bus = self.monitor.enter(self.base() + i as u64);
            self.monitor.invalidate(i as u64 + RAM, n);
            let h = n.min(head.len());
            if h != 0 {
                self.write_beats(i, &head[..h]);
                head = &head[h..];
            }
            if h != n {
                self.write_beats(i + h, &tail[..n - h]);
                tail = &tail[n - h..];
            }
            i += n;
        }
    }
    fn write_beats(&self, mut i: usize, mut bytes: &[u8]) {
        #[cfg(target_arch = "x86_64")]
        if bytes.len() >= 64 {
            unsafe {
                Self::transfer(
                    bytes.as_ptr(),
                    self.ptr.as_ptr().cast::<u8>().add(i),
                    bytes.len(),
                );
            }
            return;
        }

        if i & 7 != 0 && !bytes.is_empty() {
            let n = (8 - (i & 7)).min(bytes.len());
            let mut b = [0; 8];
            b[..n].copy_from_slice(&bytes[..n]);
            self.merge(i, n, u64::from_le_bytes(b));
            i += n;
            bytes = &bytes[n..];
        }
        let (words, tail) = bytes.as_chunks::<8>();
        for w in words {
            self.word(i)
                .store(u64::from_le_bytes(*w), Ordering::Release);
            i += 8;
        }
        if !tail.is_empty() {
            let mut b = [0; 8];
            b[..tail.len()].copy_from_slice(tail);
            self.merge(i, tail.len(), u64::from_le_bytes(b));
        }
    }
    pub fn atomic(&self, p: u64, n: u8, op: u32, val: u64, local: bool) -> u64 {
        let _bus = self.monitor.enter(self.base() + p - RAM);
        let tag = p | u64::from(n == 8);
        let i = (p - RAM) as usize;
        let signed = |v| if n == 4 { v as i32 as i64 as u64 } else { v };
        let old = signed(self.load(i, n));
        let val = signed(val);
        if op == 2 {
            self.monitor.tag.store(tag, Ordering::Relaxed);
            return old;
        }
        let matched = self.monitor.tag.swap(u64::MAX, Ordering::Relaxed) == tag;
        if op == 3 && !(local && matched) {
            return 1;
        }
        let v = match op {
            0 => old.wrapping_add(val),
            1 | 3 => val,
            4 => old ^ val,
            8 => old | val,
            12 => old & val,
            16 => (old as i64).min(val as i64) as u64,
            20 => (old as i64).max(val as i64) as u64,
            24 => old.min(val),
            28 => old.max(val),
            _ => unreachable!(),
        };

        self.store(i, n, v);
        if op == 3 { 0 } else { old }
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        unsafe { munmap(self.ptr.as_ptr().cast(), RAM_SIZE) };
    }
}
