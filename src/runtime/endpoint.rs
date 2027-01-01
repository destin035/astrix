use std::{
    env,
    fs::{self, File, TryLockError},
    io::{self, ErrorKind},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

unsafe extern "C" {
    safe fn geteuid() -> u32;
}

fn check_private_dir(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != geteuid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} must be a private directory owned by the current user",
                path.display()
            ),
        ));
    }
    Ok(())
}

pub(super) fn socket(create: bool) -> io::Result<PathBuf> {
    let dir = if let Some(base) = env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        let base = PathBuf::from(base);
        if !base.is_absolute() {
            return Err(io::Error::other("XDG_RUNTIME_DIR must be absolute"));
        }
        check_private_dir(&base)?;
        base.join("astrix")
    } else {
        PathBuf::from(format!("/tmp/astrix-{}", geteuid()))
    };
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    check_private_dir(&dir)?;
    Ok(dir.join("control.sock"))
}

// The directory itself is the lifetime lock: there is no pidfile to chase or
// lock file to unlink. Only the owner of the lock may replace a stale socket.
pub(super) struct Endpoint {
    pub(super) listener: UnixListener,
    path: PathBuf,
    _lock: File,
}

impl Endpoint {
    pub(super) fn bind() -> io::Result<Self> {
        let path = socket(true)?;
        let lock = File::open(path.parent().unwrap())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("Astrix is already running"));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let listener = match UnixListener::bind(&path) {
            Err(e) if e.kind() == ErrorKind::AddrInUse => {
                if !fs::symlink_metadata(&path)?.file_type().is_socket() {
                    return Err(io::Error::other(
                        "control socket path is occupied by a non-socket",
                    ));
                }
                match UnixStream::connect(&path) {
                    Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                        fs::remove_file(&path)?;
                        UnixListener::bind(&path)?
                    }
                    _ => return Err(io::Error::other("control socket is already in use")),
                }
            }
            result => result?,
        };
        Ok(Self {
            listener,
            path,
            _lock: lock,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Remove the name while we still hold the lock.
        let _ = fs::remove_file(&self.path);
    }
}
