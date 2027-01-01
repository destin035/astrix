mod endpoint;

use crate::{Command as Action, firmware};
use endpoint::Endpoint;
use std::{
    env,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};

const CONTROL_PREFIX: &str = "ASTRIX ";
const STARTED: &str = "Astrix started.";
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_MESSAGE: usize = 4096;
const MAX_CLIENTS: usize = 64;

unsafe extern "C" {
    safe fn setsid() -> i32;
    safe fn shutdown(fd: i32, how: i32) -> i32;
    unsafe fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
}

pub(super) fn start(package: Option<&Path>) -> io::Result<()> {
    // stdout and stderr share a private readiness channel, not the caller's
    // terminal or pipes. A successful return means the listener is bound.
    let (ready, child_end) = UnixStream::pair()?;
    // Loading a real firmware package may take longer than the empty service startup.
    if package.is_none() {
        ready.set_read_timeout(Some(Duration::from_secs(10)))?;
    }
    let mut command = Command::new(env::current_exe()?);
    command.args(["start", "--foreground"]);
    if let Some(path) = package {
        // The child detaches into "/" rather than inheriting the caller's cwd.
        command.arg("--firmware").arg(std::path::absolute(path)?);
    }
    command
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(child_end.try_clone()?))
        .stderr(OwnedFd::from(child_end));
    // Only the async-signal-safe setsid call runs between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn()?;
    drop(command); // The parent must not keep the child's end of the pipe open.
    let mut line = String::new();
    let announced = BufReader::new(ready.take(MAX_MESSAGE as u64)).read_line(&mut line);
    match announced {
        Ok(_) if line.trim_end() == STARTED => {
            println!("{STARTED}");
            Ok(())
        }
        result => {
            // Only the process we just spawned can be terminated here.
            let _ = child.kill();
            let _ = child.wait();
            result?;
            let msg = line.trim().trim_start_matches("astrix: ");
            Err(io::Error::other(if msg.is_empty() {
                "service exited before becoming ready"
            } else {
                msg
            }))
        }
    }
}

fn read_message(stream: &UnixStream) -> io::Result<String> {
    let mut message = String::new();
    stream
        .take(MAX_MESSAGE as u64 + 1)
        .read_to_string(&mut message)?;
    if message.len() > MAX_MESSAGE {
        return Err(io::Error::other("control message too long"));
    }
    Ok(message)
}

fn set_timeouts(stream: &UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

pub(super) fn request(args: &[&str], status: bool) -> io::Result<()> {
    let body = format!("{CONTROL_PREFIX}{}", args.join(" "));
    if body.len() > MAX_MESSAGE {
        return Err(io::Error::other("command too long"));
    }
    let mut stream = match endpoint::socket(false).and_then(UnixStream::connect) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            if status {
                println!("Stopped");
                return Ok(());
            }
            return Err(io::Error::other("Astrix is not running"));
        }
        Err(e) => return Err(e),
    };
    set_timeouts(&stream)?;
    stream.write_all(body.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let response = read_message(&stream)?;
    match response.split_once('\n') {
        Some(("ok", output)) => io::stdout().lock().write_all(output.as_bytes()),
        Some(("error", message)) => Err(io::Error::other(message)),
        _ => Err(io::Error::other("invalid service response")),
    }
}

fn reply(mut stream: UnixStream, response: &str) {
    let _ = stream.write_all(response.as_bytes());
}

// Waking a blocking accept through shutdown works for both a stop request
// and SIGINT/SIGTERM. The handler does not allocate, log or take any locks.
static LISTEN_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn stop_listening(_: i32) {
    let fd = LISTEN_FD.swap(-1, Ordering::SeqCst);
    if fd >= 0 {
        shutdown(fd, 2); // SHUT_RDWR
    }
}

fn handle(stream: UnixStream, stop: &SyncSender<UnixStream>, _images: &firmware::Images) {
    if set_timeouts(&stream).is_err() {
        return;
    }
    let message = match read_message(&stream) {
        Ok(body) => body,
        Err(_) => return,
    };
    let Some(body) = message.strip_prefix(CONTROL_PREFIX) else {
        return reply(stream, "error\ninvalid control request");
    };
    let args: Vec<_> = body.split(' ').collect();
    let response = match Action::parse(&args) {
        Some(Action::Stop) => {
            match stop.try_send(stream) {
                Ok(()) => stop_listening(0),
                Err(mpsc::TrySendError::Full(s) | mpsc::TrySendError::Disconnected(s)) => {
                    reply(s, "error\nAstrix is stopping")
                }
            }
            return;
        }
        Some(Action::Status) => "ok\nRunning\n",
        Some(Action::ServerList | Action::ConsoleList) => "ok\n",
        Some(Action::ServerCreate(_)) => "error\nserver create is not implemented yet",
        Some(Action::ServerDelete(_)) => "error\nserver delete is not implemented yet",
        Some(Action::ConsoleConnect(_)) => "error\nconsole connections are not implemented yet",
        _ => "error\ninvalid control request",
    };
    reply(stream, response);
}

pub(super) fn serve(package: Option<&Path>) -> io::Result<()> {
    let images = Arc::new(package.map(firmware::load).transpose()?.unwrap_or_default());
    let endpoint = Endpoint::bind()?;
    let (stop_tx, stop_rx) = mpsc::sync_channel(1);
    let clients = Arc::new(());
    LISTEN_FD.store(endpoint.listener.as_raw_fd(), Ordering::SeqCst);
    // The listener remains alive until after the handlers have been disarmed.
    let result = (|| {
        for sig in [2, 15] {
            // SIGINT, SIGTERM on Linux
            if unsafe { signal(sig, stop_listening) } == usize::MAX {
                return Err(io::Error::last_os_error());
            }
        }
        {
            let mut out = io::stdout().lock();
            writeln!(out, "{STARTED}")?;
            out.flush()?;
        }
        while LISTEN_FD.load(Ordering::SeqCst) >= 0 {
            let stream = match endpoint.listener.accept() {
                Ok((s, _)) => s,
                Err(_) if LISTEN_FD.load(Ordering::SeqCst) < 0 => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if Arc::strong_count(&clients) > MAX_CLIENTS {
                reply(stream, "error\nservice is busy");
                continue;
            }
            let stop_tx = stop_tx.clone();
            let images = Arc::clone(&images);
            let permit = Arc::clone(&clients);
            // A stalled client never holds up accept, status or stop. Each
            // short-lived control connection permits just one bounded request.
            thread::Builder::new().spawn(move || {
                let _permit = permit;
                handle(stream, &stop_tx, &images);
            })?;
        }
        Ok(())
    })();
    LISTEN_FD.store(-1, Ordering::SeqCst);
    drop(endpoint);
    if let Ok(stream) = stop_rx.try_recv() {
        reply(stream, "ok\nAstrix stopped.\n");
    }
    result
}
