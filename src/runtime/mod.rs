mod console;
mod endpoint;
use crate::hardware::{BootImage, Server};
use std::collections::BTreeMap;
use std::sync::Mutex;
struct Registry {
    servers: BTreeMap<String, Server>,
    sequence: u64,
    image: Option<Arc<BootImage>>,
    firmware: firmware::Images,
}
impl Registry {
    fn port(&self, n: &str) -> io::Result<&Arc<crate::hardware::ethernet::Jack>> {
        n.rsplit_once(':')
            .and_then(|(d, p)| {
                self.servers.get(d)?.ports.get(match p {
                    "eth0" => 0,
                    "eth1" => 1,
                    _ => return None,
                })
            })
            .ok_or_else(|| io::Error::other("port not found"))
    }
    fn create(&mut self, name: Option<&str>) -> io::Result<String> {
        let name = match name {
            Some(n) => n.to_owned(),
            None => loop {
                let n = self.sequence;
                self.sequence += 1;
                let suggestion = format!(
                    "{}-{}{}",
                    ["quiet", "brisk", "mellow", "keen"][(n / 4 % 4) as usize],
                    ["cedar", "maple", "willow", "birch"][(n % 4) as usize],
                    if n < 16 {
                        String::new()
                    } else {
                        (n / 16).to_string()
                    }
                );
                if !self.servers.contains_key(&suggestion) {
                    break suggestion;
                }
            },
        };
        if self.servers.contains_key(&name) {
            return Err(io::Error::other("server already exists"));
        }
        if self.image.is_none() {
            self.image = Some(Arc::new(BootImage::assemble(&self.firmware)?));
            // All instances share the same immutable factory ROM and NOR.
            self.firmware.retain(|k, _| {
                ![
                    "bison.bootrom",
                    "bison.fsbl",
                    "bison.opensbi",
                    "bison.uefi",
                    "bison.dtb",
                    "bison.emmc",
                ]
                .contains(&k.as_str())
            });
        }
        self.servers.insert(
            name.clone(),
            Server::new(self.image.as_ref().unwrap().clone())?,
        );
        Ok(name + "\n")
    }
}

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
        // Resolve the caller's selected image before the daemon detaches.
        command.arg("--firmware").arg(std::path::absolute(path)?);
    }
    command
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
    writeln!(stream, "{body}")?;
    if matches!(args,["console",name] if *name!="list") {
        return console::client(stream);
    }
    stream.shutdown(Shutdown::Write)?;
    let mut response = BufReader::new(stream);
    let mut status = String::new();
    response.read_line(&mut status)?;
    match status.as_str() {
        "ok\n" => {
            io::copy(&mut response, &mut io::stdout().lock())?;
            Ok(())
        }
        "error\n" => {
            let mut msg = String::new();
            response.take(MAX_MESSAGE as u64).read_to_string(&mut msg)?;
            Err(io::Error::other(msg))
        }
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

fn handle(mut stream: UnixStream, stop: &SyncSender<UnixStream>, registry: &Mutex<Registry>) {
    if set_timeouts(&stream).is_err() {
        return;
    }
    let mut message = Vec::new();
    loop {
        let mut byte = [0];
        if stream.read_exact(&mut byte).is_err() {
            return;
        }
        if byte[0] == b'\n' {
            break;
        }
        if message.len() == MAX_MESSAGE {
            return reply(stream, "error\ncommand too long");
        }
        message.push(byte[0]);
    }
    let Ok(message) = std::str::from_utf8(&message) else {
        return reply(stream, "error\ninvalid UTF-8");
    };
    let Some(body) = message.strip_prefix(CONTROL_PREFIX) else {
        return reply(stream, "error\ninvalid control request");
    };
    let args: Vec<_> = body.split(' ').collect();
    let action = Action::parse(&args);
    if matches!(action, Some(Action::Stop)) {
        match stop.try_send(stream) {
            Ok(()) => stop_listening(0),
            Err(mpsc::TrySendError::Full(s) | mpsc::TrySendError::Disconnected(s)) => {
                reply(s, "error\nAstrix is stopping")
            }
        };
        return;
    }
    if let Some(Action::ConsoleConnect(name)) = action {
        let port = name.strip_suffix(":host").and_then(|name| {
            registry
                .lock()
                .unwrap()
                .servers
                .get(name)
                .map(|s| s.serial.clone())
        });
        if let Some(port) = port {
            let _ = console::serve(stream, port);
        } else {
            reply(stream, "error\nconsole not found")
        }
        return;
    }
    let response = match action {
        Some(Action::Status) => Ok("Running\n".into()),
        Some(Action::ServerCreate(n)) => registry.lock().unwrap().create(n),
        Some(Action::ServerList | Action::ConsoleList) => {
            let reg = registry.lock().unwrap();
            let suffix = if matches!(action, Some(Action::ConsoleList)) {
                ":host\n"
            } else {
                "\n"
            };
            Ok(reg.servers.keys().map(|k| format!("{k}{suffix}")).collect())
        }
        Some(Action::PortList) => Ok(registry
            .lock()
            .unwrap()
            .servers
            .keys()
            .map(|n| format!("{n}:eth0\n{n}:eth1\n"))
            .collect()),
        Some(Action::PortDisconnect(n)) => {
            let reg = registry.lock().unwrap();
            reg.port(n).and_then(|p| {
                if p.disconnect() {
                    Ok(String::new())
                } else {
                    Err(io::Error::other("port is not connected"))
                }
            })
        }
        Some(Action::PortConnect(a, b)) => {
            let reg = registry.lock().unwrap();
            reg.port(a)
                .and_then(|x| {
                    reg.port(b)
                        .and_then(|y| crate::hardware::ethernet::Jack::connect(x, y))
                })
                .map(|_| String::new())
        }
        Some(Action::ServerDelete(n)) => {
            let mut reg = registry.lock().unwrap();
            let s = reg.servers.remove(n);
            if let Some(s) = &s {
                for p in &s.ports {
                    p.disconnect();
                }
            }
            drop(reg);
            s.map(|_| String::new())
                .ok_or_else(|| io::Error::other("server not found"))
        }
        _ => Err(io::Error::other("invalid control request")),
    };
    match response {
        Ok(body) => reply(stream, &format!("ok\n{body}")),
        Err(e) => reply(stream, &format!("error\n{e}")),
    }
}

pub(super) fn serve(package: Option<&Path>) -> io::Result<()> {
    let images = package.map(firmware::load).transpose()?.unwrap_or_default();
    let registry = Arc::new(Mutex::new(Registry {
        servers: BTreeMap::new(),
        sequence: 0,
        firmware: images,
        image: None,
    }));
    let endpoint = Endpoint::bind()?;
    env::set_current_dir("/")?;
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
            let registry = Arc::clone(&registry);
            let permit = Arc::clone(&clients);
            // A stalled client never holds up accept, status or stop. Each
            // short-lived control connection permits just one bounded request.
            thread::Builder::new().spawn(move || {
                let _permit = permit;
                handle(stream, &stop_tx, &registry);
            })?;
        }
        Ok(())
    })();
    LISTEN_FD.store(-1, Ordering::SeqCst);
    registry.lock().unwrap().servers.clear();
    drop(endpoint);
    if let Ok(stream) = stop_rx.try_recv() {
        reply(stream, "ok\nAstrix stopped.\n");
    }
    result
}
