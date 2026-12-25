//! Command line for `softwaked` (Phase-1 voice daemon).
//!
//! Subcommands:
//! - `softwaked` / `softwaked status`: print initial state (`sleep`)
//! - `softwaked serve [--socket <path>] [--soul-dir <dir>]`: run the IPC server
//! - `softwaked ctl [--socket <path>] <status|wake|sleep|hibernate|resume|mute|unmute|reload-soul>`
//! - `softwaked --help`

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use softwake_ipc::{Client, Command, Status, resolve_socket_path};
use softwake_soul::resolve_soul_dir;
use softwake_state::{CooldownConfig, Machine};

use crate::serve;

#[derive(Debug, PartialEq, Eq)]
enum CtlAction {
    Status,
    Wake,
    Sleep,
    Hibernate,
    Resume,
    Mute,
    Unmute,
    ReloadSoul,
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Status,
    Help,
    Serve {
        socket: Option<PathBuf>,
        soul_dir: Option<PathBuf>,
    },
    Ctl {
        socket: Option<PathBuf>,
        action: CtlAction,
    },
}

/// Entry point invoked by `main`.
pub fn execute<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    match parse_args(args) {
        Ok(Mode::Status) => {
            let machine = Machine::new(CooldownConfig::default());
            println!("softwaked state: {}", machine.state());
            ExitCode::SUCCESS
        }
        Ok(Mode::Help) => {
            print_help();
            ExitCode::SUCCESS
        }
        Ok(Mode::Serve { socket, soul_dir }) => {
            let dir = match resolve_soul_dir(soul_dir.as_deref()) {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    return ExitCode::from(1);
                }
            };
            match serve::run(socket.as_deref(), dir) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    ExitCode::from(1)
                }
            }
        }
        Ok(Mode::Ctl { socket, action }) => run_ctl(socket.as_deref(), &action),
        Err(message) => {
            eprintln!("softwaked: {message}");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn run_ctl(socket: Option<&Path>, action: &CtlAction) -> ExitCode {
    let path = match resolve_socket_path(socket) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("softwaked: {error}");
            return ExitCode::from(1);
        }
    };
    let mut client = match Client::connect(&path) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("softwaked: {error}");
            return ExitCode::from(1);
        }
    };
    let result = match action {
        CtlAction::Status => client.call(Command::GetStatus),
        CtlAction::Wake => client.call(Command::WakeFromUi),
        CtlAction::Sleep => client.call(Command::Sleep),
        CtlAction::Hibernate => client.call(Command::Hibernate),
        CtlAction::Resume => client.call(Command::UiResume),
        CtlAction::Mute => client.set_mic_mute(true),
        CtlAction::Unmute => client.set_mic_mute(false),
        CtlAction::ReloadSoul => client.call(Command::ReloadSoul),
    };
    match result {
        Ok(status) => {
            println!("{}", format_status(&status));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("softwaked: {error}");
            ExitCode::from(1)
        }
    }
}

fn format_status(status: &Status) -> String {
    let mute = if status.mic_muted { " muted" } else { "" };
    let capture = if status.capture_running {
        "capture=on"
    } else {
        "capture=off"
    };
    match status.detail.as_deref() {
        Some(detail) => format!("state={} {capture}{mute} ({detail})", status.state),
        None => format!("state={} {capture}{mute}", status.state),
    }
}

fn parse_args<I>(args: I) -> Result<Mode, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(Mode::Status);
    };
    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Mode::Help),
        "status" => {
            if let Some(extra) = iter.next() {
                return Err(format!("unexpected argument `{extra}`"));
            }
            Ok(Mode::Status)
        }
        "serve" => parse_serve(iter),
        "ctl" => parse_ctl(iter),
        other => Err(format!("unknown subcommand `{other}`")),
    }
}

fn parse_serve<I>(mut iter: I) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut socket = None;
    let mut soul_dir = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--socket requires a path".to_owned())?;
                socket = Some(PathBuf::from(value));
            }
            "--soul-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--soul-dir requires a path".to_owned())?;
                soul_dir = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown serve flag `{other}`")),
        }
    }
    Ok(Mode::Serve { socket, soul_dir })
}

fn parse_ctl<I>(mut iter: I) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut socket = None;
    let mut action = None;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--socket requires a path".to_owned())?;
                socket = Some(PathBuf::from(value));
            }
            "status" => action = Some(CtlAction::Status),
            "wake" => action = Some(CtlAction::Wake),
            "sleep" => action = Some(CtlAction::Sleep),
            "hibernate" => action = Some(CtlAction::Hibernate),
            "resume" => action = Some(CtlAction::Resume),
            "mute" => action = Some(CtlAction::Mute),
            "unmute" => action = Some(CtlAction::Unmute),
            "reload-soul" => action = Some(CtlAction::ReloadSoul),
            other => return Err(format!("unknown ctl command `{other}`")),
        }
    }
    let Some(action) = action else {
        return Err(
            "ctl requires a command (status|wake|sleep|hibernate|resume|mute|unmute|reload-soul)"
                .to_owned(),
        );
    };
    Ok(Mode::Ctl { socket, action })
}

fn print_help() {
    println!(
        "\
softwaked - Softwake Phase-1 local voice daemon

USAGE:
  softwaked [status]
  softwaked serve [--socket <path>] [--soul-dir <dir>]
  softwaked ctl [--socket <path>] <status|wake|sleep|hibernate|resume|mute|unmute|reload-soul>
"
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{CtlAction, Mode, parse_args};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_serve_and_ctl_flags() {
        assert_eq!(parse_args(args(&[])).expect("default"), Mode::Status);
        assert_eq!(
            parse_args(args(&[
                "serve",
                "--socket",
                "/tmp/a.sock",
                "--soul-dir",
                "/tmp/soul"
            ]))
            .expect("serve"),
            Mode::Serve {
                socket: Some(PathBuf::from("/tmp/a.sock")),
                soul_dir: Some(PathBuf::from("/tmp/soul")),
            }
        );
        assert_eq!(
            parse_args(args(&["ctl", "--socket", "/tmp/a.sock", "wake"])).expect("ctl"),
            Mode::Ctl {
                socket: Some(PathBuf::from("/tmp/a.sock")),
                action: CtlAction::Wake,
            }
        );
        assert!(parse_args(args(&["unknown"])).is_err());
        assert!(parse_args(args(&["ctl"])).is_err());
    }
}
