#[cfg(target_os = "linux")]
mod firmware;
#[cfg(target_os = "linux")]
mod hardware;
#[cfg(target_os = "linux")]
mod runtime;

#[cfg(not(target_os = "linux"))]
compile_error!("Astrix currently supports Linux only.");

use std::{env, path::Path, process::ExitCode};

const USAGE: &str = "\
Usage:
  astrix start [--firmware <package>] [--foreground]
  astrix stop
  astrix status
  astrix firmware create <package> <key>=<file>...
  astrix firmware update <package> <key>=<file>...
  astrix firmware list <package>
  astrix firmware extract <package> [<key> [<output>]]
  astrix server create [--name <name>]
  astrix server list
  astrix server delete <name>
  astrix port list
  astrix port connect <port> <port>
  astrix port disconnect <port>
  astrix console list
  astrix console <device>:<interface>";

#[derive(PartialEq)]
enum Command<'a> {
    Start {
        foreground: bool,
        firmware: Option<&'a str>,
    },
    FirmwareCreate(&'a str, &'a [&'a str]),
    FirmwareUpdate(&'a str, &'a [&'a str]),
    FirmwareList(&'a str),
    FirmwareExtract(&'a str, Option<&'a str>, Option<&'a str>),
    Stop,
    Status,
    ServerCreate(Option<&'a str>),
    ServerList,
    ServerDelete(&'a str),
    PortList,
    PortConnect(&'a str, &'a str),
    PortDisconnect(&'a str),
    ConsoleList,
    ConsoleConnect(&'a str),
}

impl<'a> Command<'a> {
    fn parse(args: &'a [&'a str]) -> Option<Self> {
        fn name(s: &str) -> bool {
            !s.is_empty()
                && !s.starts_with('-')
                && !s.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control())
        }
        let port = |s: &str| s.split_once(':').is_some_and(|(d, i)| name(d) && name(i));
        match args {
            ["port", "list"] => Some(Self::PortList),
            ["port", "connect", a, b] if port(a) && port(b) => Some(Self::PortConnect(a, b)),
            ["port", "disconnect", a] if port(a) => Some(Self::PortDisconnect(a)),
            ["start", options @ ..] => {
                let mut foreground = false;
                let mut firmware = None;
                let mut options = options.iter().copied();
                while let Some(arg) = options.next() {
                    match arg {
                        "--foreground" if !foreground => foreground = true,
                        "--firmware" if firmware.is_none() => {
                            let path = options.next()?;
                            if path.is_empty() || path.starts_with('-') {
                                return None;
                            }
                            firmware = Some(path);
                        }
                        _ => return None,
                    }
                }
                Some(Self::Start {
                    foreground,
                    firmware,
                })
            }
            ["firmware", "create", package, specs @ ..] if !specs.is_empty() => {
                Some(Self::FirmwareCreate(package, specs))
            }
            ["firmware", "update", package, specs @ ..] if !specs.is_empty() => {
                Some(Self::FirmwareUpdate(package, specs))
            }
            ["firmware", "list", package] => Some(Self::FirmwareList(package)),
            ["firmware", "extract", package] => Some(Self::FirmwareExtract(package, None, None)),
            ["firmware", "extract", package, key] => {
                Some(Self::FirmwareExtract(package, Some(key), None))
            }
            ["firmware", "extract", package, key, output] => {
                Some(Self::FirmwareExtract(package, Some(key), Some(output)))
            }
            ["stop"] => Some(Self::Stop),
            ["status"] => Some(Self::Status),
            ["server", "create"] => Some(Self::ServerCreate(None)),
            ["server", "create", "--name", n] if name(n) => Some(Self::ServerCreate(Some(n))),
            ["server", "list"] => Some(Self::ServerList),
            ["server", "delete", n] if name(n) => Some(Self::ServerDelete(n)),
            ["console", "list"] => Some(Self::ConsoleList),
            ["console", n] if n.split_once(':').is_some_and(|(d, i)| name(d) && name(i)) => {
                Some(Self::ConsoleConnect(n))
            }
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    let Ok(argv) = env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("astrix: arguments must be UTF-8");
        return ExitCode::from(2);
    };
    let args: Vec<_> = argv.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), [] | ["--help"] | ["-h"] | ["help"]) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some(cmd) = Command::parse(&args) else {
        eprintln!("astrix: invalid arguments\n{USAGE}");
        return ExitCode::from(2);
    };
    let result = match cmd {
        Command::Start {
            foreground,
            firmware,
        } => {
            let default = Path::new("astrix.fw");
            let path = match firmware {
                Some(p) => Ok(Some(Path::new(p))),
                None => match default.symlink_metadata() {
                    Ok(_) => Ok(Some(default)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                },
            };
            path.and_then(|p| {
                if foreground {
                    runtime::serve(p)
                } else {
                    runtime::start(p)
                }
            })
        }
        Command::FirmwareUpdate(path, entries) => firmware::update(Path::new(path), entries),
        Command::FirmwareCreate(path, entries) => firmware::create(Path::new(path), entries),
        Command::FirmwareList(path) => firmware::list(Path::new(path)),
        Command::FirmwareExtract(path, key, output) => {
            firmware::extract(Path::new(path), key, output.map(Path::new))
        }
        _ => runtime::request(&args, cmd == Command::Status),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "astrix: {e}");
            ExitCode::FAILURE
        }
    }
}
