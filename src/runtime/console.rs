use super::*;
use crate::hardware::Serial;
use std::{io::IsTerminal, os::fd::RawFd, sync::atomic::AtomicBool};

#[repr(C)]
struct Poll {
    fd: RawFd,
    events: i16,
    revents: i16,
}
unsafe extern "C" {
    fn poll(fds: *mut Poll, n: usize, ms: i32) -> i32;
}

static DETACH: AtomicBool = AtomicBool::new(false);
extern "C" fn request_detach(_: i32) {
    DETACH.store(true, Ordering::Relaxed)
}
struct Terminal(Option<String>);
impl Terminal {
    fn enter() -> io::Result<Self> {
        if !io::stdin().is_terminal() {
            return Ok(Self(None));
        }
        let state = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()?;
        if !state.status.success() {
            return Err(io::Error::other("cannot read terminal settings"));
        }
        let saved = Self(Some(String::from_utf8_lossy(&state.stdout).trim().into()));
        if !Command::new("stty")
            .args(["raw", "-echo"])
            .status()?
            .success()
        {
            return Err(io::Error::other("cannot enter raw terminal mode"));
        }
        Ok(saved)
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            let _ = Command::new("stty").arg(s).status();
        }
    }
}

pub(super) fn client(mut s: UnixStream) -> io::Result<()> {
    fn line(s: &mut UnixStream) -> io::Result<String> {
        let mut v = Vec::new();
        for _ in 0..MAX_MESSAGE {
            let mut c = [0];
            s.read_exact(&mut c)?;
            if c[0] == b'\n' {
                break;
            }
            v.push(c[0]);
        }
        String::from_utf8(v).map_err(io::Error::other)
    }
    let status = line(&mut s)?;
    if status != "attached" {
        let mut msg = String::new();
        s.take(MAX_MESSAGE as u64).read_to_string(&mut msg)?;
        return Err(io::Error::other(msg));
    }
    s.set_read_timeout(None)?;
    // This process serves just this console. Leave through the same RAII path
    // for a signal as for Ctrl+] so its caller does not inherit raw mode.
    for sig in [1, 2, 15] {
        if unsafe { signal(sig, request_detach) } == usize::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    let _raw = Terminal::enter()?;
    let mut fds = [
        Poll {
            fd: s.as_raw_fd(),
            events: 1,
            revents: 0,
        },
        Poll {
            fd: 0,
            events: 1,
            revents: 0,
        },
    ];
    let mut buf = [0u8; 4096];
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    while !DETACH.load(Ordering::Relaxed) {
        if unsafe { poll(fds.as_mut_ptr(), fds.len(), 200) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents != 0 {
            let n = s.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
            output.flush()?;
        }
        if fds[1].revents != 0 {
            let n = input.read(&mut buf)?;
            if n == 0 {
                fds[1].fd = -1;
                continue;
            }
            let stop = buf[..n].iter().position(|b| *b == 0x1d);
            s.write_all(&buf[..stop.unwrap_or(n)])?;
            if stop.is_some() {
                break;
            }
        }
    }
    Ok(())
}
pub(super) fn serve(mut s: UnixStream, port: Arc<Serial>) -> io::Result<()> {
    s.write_all(b"attached\n")?;
    let mut rx = s.try_clone()?;
    rx.set_read_timeout(None)?;
    let done = Arc::new(AtomicBool::new(false));
    let quit = done.clone();
    let input = port.clone();
    let t = thread::Builder::new().spawn(move || {
        let mut b = [0; 1024];
        loop {
            match rx.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => input.send(&b[..n]),
            }
        }
        quit.store(true, Ordering::Release);
    })?;
    let mut pos = 0;
    while !port.closed() && !done.load(Ordering::Acquire) {
        let bytes = port.read(&mut pos);
        if bytes.is_empty() {
            port.wait_output(pos)
        } else if s.write_all(&bytes).is_err() {
            break;
        }
    }
    let _ = s.shutdown(Shutdown::Both);
    let _ = t.join();
    Ok(())
}
