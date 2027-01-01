#[cfg(target_os = "linux")]
mod runtime;

#[cfg(not(target_os = "linux"))]
compile_error!("Astrix currently supports Linux only.");

use std::{env, process::ExitCode};

const USAGE: &str = "\
Usage:
  astrix start [--foreground]
  astrix stop
  astrix status
  astrix server create [--name <name>]
  astrix server list
  astrix server delete <name>
  astrix console list
  astrix console <device>:<interface>";

#[derive(PartialEq)]
enum Command<'a> {
    Start { foreground: bool },
    Stop,
    Status,
    ServerCreate(Option<&'a str>),
    ServerList,
    ServerDelete(&'a str),
    ConsoleList,
    ConsoleConnect(&'a str),
}

impl<'a> Command<'a> {
    fn parse(args: &[&'a str]) -> Option<Self> {
        fn name(s: &str) -> bool {
            !s.is_empty()
                && !s.starts_with('-')
                && !s.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control())
        }
        match args {
            ["start"] => Some(Self::Start { foreground: false }),
            ["start", "--foreground"] => Some(Self::Start { foreground: true }),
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
        Command::Start { foreground: true } => runtime::serve(),
        Command::Start { foreground: false } => runtime::start(),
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
