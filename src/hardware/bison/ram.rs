use super::RAM_SIZE;
use std::{
    ffi::c_void,
    io,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    slice,
};
unsafe extern "C" {
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn madvise(addr: *mut c_void, length: usize, advice: i32) -> i32;
    fn munmap(addr: *mut c_void, length: usize) -> i32;
}
// Private anonymous DDR: Linux shares zero pages until each instance writes.
impl Ram {
    // Discard private anonymous pages: subsequent reads see zero without
    // allocating or writing 512 MiB per reboot.
    pub(super) fn clear(&mut self) {
        const MADV_DONTNEED: i32 = 4;
        if unsafe { madvise(self.0.as_ptr().cast(), RAM_SIZE, MADV_DONTNEED) } != 0 {
            self.fill(0);
        }
    }
    pub(super) fn new() -> io::Result<Self> {
        const MAP_PRIVATE: i32 = 0x02;
        const MAP_ANONYMOUS: i32 = 0x20;
        let p = unsafe {
            mmap(
                std::ptr::null_mut(),
                RAM_SIZE,
                3,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Ram(
            NonNull::new(p.cast()).expect("Linux does not map user memory at address zero")
        ))
    }
}
pub(super) struct Ram(NonNull<u8>);
// Each mapping is uniquely owned and private; only one hart mutates it.
unsafe impl Send for Ram {}
impl Deref for Ram {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.0.as_ptr(), RAM_SIZE) }
    }
}
impl DerefMut for Ram {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.0.as_ptr(), RAM_SIZE) }
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        unsafe { munmap(self.0.as_ptr().cast(), RAM_SIZE) };
    }
}
