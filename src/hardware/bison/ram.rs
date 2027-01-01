use super::RAM_SIZE;
use std::{
    ffi::c_void,
    fs::File,
    io::{self, Write},
    ops::{Deref, DerefMut},
    os::fd::{AsRawFd, FromRawFd},
    ptr::NonNull,
    slice,
};
unsafe extern "C" {
    fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> i32;
}
// Sparse, anonymous backing shared by all instances. It is never modified
// after construction; guest writes only touch the writer's private pages.
pub(crate) struct RamImage(File);
impl RamImage {
    pub fn new(boot: &[u8]) -> io::Result<Self> {
        if boot.is_empty() || boot.len() > RAM_SIZE {
            return Err(io::Error::other(
                "host.boot must be nonempty and fit in Bison's 512 MiB RAM",
            ));
        }
        let fd = unsafe { memfd_create(c"astrix-bison-ram".as_ptr(), 1) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // memfd_create returns a new owned file descriptor on success.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.set_len(RAM_SIZE as u64)?;
        file.write_all(boot)?;
        Ok(Self(file))
    }
    pub(super) fn map(&self) -> io::Result<Ram> {
        let p = unsafe { mmap(std::ptr::null_mut(), RAM_SIZE, 3, 2, self.0.as_raw_fd(), 0) };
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
// The immutable backing file is never truncated while the mapping exists.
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
