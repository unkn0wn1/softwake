//! Command line for `softwaked` (Phase-1 local voice daemon).
//!
//! Subcommands:
//! - `softwaked` / `softwaked status`: print initial state (`sleep`)
//! - `softwaked serve [options]`: run the event-driven actor daemon + push IPC server
//! - `softwaked setup [options]`: download missing Phase-1 ONNX/GGUF models + default soul pack
//! - `softwaked doctor [options]`: run hardware, AEC3, model, and llama-server diagnostics
//! - `softwaked ctl [--socket <path>] <status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|say "...">`
//! - `softwaked --help`

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use softwake_ipc::{Client, Command, DaemonEvent, ServerMessage, Status, resolve_socket_path};
use softwake_soul::resolve_soul_dir;
use softwake_state::{CooldownConfig, Machine};

use crate::doctor::{DoctorOptions, format_doctor_report, run_doctor};
use crate::serve::{self, ServeOptions};
use crate::setup::{DEFAULT_LLM_URL, SetupOptions, SttChoice, format_setup_report, run_setup};

#[derive(Debug, PartialEq, Eq)]
enum CtlAction {
    Status,
    SetupStatus,
    Wake,
    Sleep,
    Hibernate,
    Resume,
    Mute,
    Unmute,
    ReloadSoul,
    Say(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Mode {
    Status,
    Help,
    Serve {
        socket: Option<PathBuf>,
        soul_dir: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        llm_url: Option<String>,
        llm_model: Option<String>,
        llama_bin: Option<PathBuf>,
        gguf_path: Option<PathBuf>,
        mock_audio: bool,
        mock_voice: bool,
    },
    Setup {
        soul_dir: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        stt: SttChoice,
        include_llm: bool,
        dry_run: bool,
    },
    Doctor {
        soul_dir: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        llm_url: Option<String>,
    },
    Ctl {
        socket: Option<PathBuf>,
        action: CtlAction,
    },
}

/// Entry point invoked by `main`.
#[allow(clippy::too_many_lines)]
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
        Ok(Mode::Serve {
            socket,
            soul_dir,
            data_dir,
            llm_url,
            llm_model,
            llama_bin,
            gguf_path,
            mock_audio,
            mock_voice,
        }) => {
            let dir = match resolve_soul_dir(soul_dir.as_deref()) {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    return ExitCode::from(1);
                }
            };
            let mut opts = ServeOptions::with_defaults(dir);
            opts.socket = socket;
            if let Some(d) = data_dir {
                opts.data_dir = d;
            }
            if let Some(url) = llm_url {
                opts.llm_url = Some(url);
            }
            if let Some(model) = llm_model {
                opts.llm_model = model;
            }
            opts.llama_bin = llama_bin;
            opts.gguf_path = gguf_path;
            opts.mock_audio = mock_audio;
            opts.mock_voice = mock_voice;

            match serve::run(&opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    ExitCode::from(1)
                }
            }
        }
        Ok(Mode::Setup {
            soul_dir,
            data_dir,
            stt,
            include_llm,
            dry_run,
        }) => {
            let dir = match resolve_soul_dir(soul_dir.as_deref()) {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    return ExitCode::from(1);
                }
            };
            let mut opts = SetupOptions::with_defaults(dir);
            if let Some(d) = data_dir {
                opts.data_dir = d;
            }
            opts.stt = stt;
            opts.include_llm = include_llm;
            opts.dry_run = dry_run;

            match run_setup(&opts) {
                Ok(report) => {
                    print!("{}", format_setup_report(&report, dry_run));
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("softwaked setup: {error}");
                    ExitCode::from(1)
                }
            }
        }
        Ok(Mode::Doctor {
            soul_dir,
            data_dir,
            llm_url,
        }) => {
            let dir = match resolve_soul_dir(soul_dir.as_deref()) {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    return ExitCode::from(1);
                }
            };
            let mut opts = DoctorOptions::with_defaults(dir);
            if let Some(d) = data_dir {
                opts.data_dir = d;
            }
            opts.llm_url = llm_url
                .or_else(|| {
                    std::env::var("SOFTWAKE_LLM_URL")
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                })
                .unwrap_or_else(|| DEFAULT_LLM_URL.to_owned());

            let report = run_doctor(&opts);
            print!("{}", format_doctor_report(&report));
            ExitCode::SUCCESS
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

    if let CtlAction::Say(text) = action {
        return run_ctl_say(&mut client, text);
    }

    if matches!(action, CtlAction::SetupStatus) {
        match client.get_setup_status() {
            Ok(setup) => {
                println!(
                    "ready={} soul={} missing_models={}",
                    setup.ready,
                    if setup.soul_ready { "ok" } else { "missing" },
                    if setup.missing_models.is_empty() {
                        "none".to_owned()
                    } else {
                        setup.missing_models.join(", ")
                    }
                );
                return ExitCode::SUCCESS;
            }
            Err(error) => {
                eprintln!("softwaked: {error}");
                return ExitCode::from(1);
            }
        }
    }

    let result = match action {
        CtlAction::Status => client.call(Command::GetStatus),
        CtlAction::Wake => client.call(Command::WakeFromUi),
        CtlAction::Sleep => client.call(Command::Sleep),
        CtlAction::Hibernate => client.call(Command::Hibernate),
        CtlAction::Resume => client.call(Command::UiResume),
        CtlAction::Mute => client.set_mic_mute(true),
        CtlAction::Unmute => client.set_mic_mute(false),
        CtlAction::ReloadSoul => client.call(Command::ReloadSoul),
        CtlAction::SetupStatus | CtlAction::Say(_) => unreachable!(),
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

fn run_ctl_say(client: &mut Client, text: &str) -> ExitCode {
    if let Err(error) = client.subscribe_events() {
        eprintln!("softwaked: {error}");
        return ExitCode::from(1);
    }
    if let Err(error) = client.send_text_turn(text) {
        eprintln!("softwaked: {error}");
        return ExitCode::from(1);
    }
    let _ = client.set_read_timeout(Some(Duration::from_secs(60)));
    let mut printed_delta = false;
    loop {
        match client.read() {
            Ok(ServerMessage::Event {
                body: DaemonEvent::AssistantDelta { text },
            }) => {
                print!("{text}");
                let _ = io::stdout().flush();
                printed_delta = true;
            }
            Ok(ServerMessage::Event {
                body: DaemonEvent::TurnCompleted { reply },
            }) => {
                if printed_delta {
                    println!();
                } else {
                    println!("{reply}");
                }
                return ExitCode::SUCCESS;
            }
            Ok(ServerMessage::Event {
                body: DaemonEvent::Error { message },
            }) => {
                if printed_delta {
                    println!();
                }
                eprintln!("softwaked: {message}");
                return ExitCode::from(1);
            }
            Ok(ServerMessage::Event {
                body: DaemonEvent::BargeIn,
            }) => {
                if printed_delta {
                    println!();
                }
                eprintln!("softwaked: interrupted by barge-in");
                return ExitCode::SUCCESS;
            }
            Ok(_) => {}
            Err(error) => {
                if printed_delta {
                    println!();
                }
                eprintln!("softwaked: {error}");
                return ExitCode::from(1);
            }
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
        Some(detail) => format!(
            "state={} phase={} {capture}{mute} ({detail})",
            status.state, status.turn_phase
        ),
        None => format!(
            "state={} phase={} {capture}{mute}",
            status.state, status.turn_phase
        ),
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
        "setup" => parse_setup(iter),
        "doctor" => parse_doctor(iter),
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
    let mut data_dir = None;
    let mut llm_url = None;
    let mut llm_model = None;
    let mut llama_bin = None;
    let mut gguf_path = None;
    let mut mock_audio = false;
    let mut mock_voice = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--socket" => {
                socket = Some(PathBuf::from(next_value(&mut iter, "--socket")?));
            }
            "--soul-dir" => {
                soul_dir = Some(PathBuf::from(next_value(&mut iter, "--soul-dir")?));
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(next_value(&mut iter, "--data-dir")?));
            }
            "--llm-url" => {
                llm_url = Some(next_value(&mut iter, "--llm-url")?);
            }
            "--llm-model" => {
                llm_model = Some(next_value(&mut iter, "--llm-model")?);
            }
            "--llama-bin" => {
                llama_bin = Some(PathBuf::from(next_value(&mut iter, "--llama-bin")?));
            }
            "--gguf" => {
                gguf_path = Some(PathBuf::from(next_value(&mut iter, "--gguf")?));
            }
            "--mock-audio" => mock_audio = true,
            "--mock-voice" => mock_voice = true,
            other => return Err(format!("unknown serve flag `{other}`")),
        }
    }
    Ok(Mode::Serve {
        socket,
        soul_dir,
        data_dir,
        llm_url,
        llm_model,
        llama_bin,
        gguf_path,
        mock_audio,
        mock_voice,
    })
}

fn parse_setup<I>(mut iter: I) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut soul_dir = None;
    let mut data_dir = None;
    let mut stt = SttChoice::MoonshineTiny;
    let mut include_llm = false;
    let mut dry_run = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--soul-dir" => {
                soul_dir = Some(PathBuf::from(next_value(&mut iter, "--soul-dir")?));
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(next_value(&mut iter, "--data-dir")?));
            }
            "--stt" => {
                let value = next_value(&mut iter, "--stt")?;
                stt = match value.as_str() {
                    "tiny" | "moonshine-tiny" => SttChoice::MoonshineTiny,
                    "base" | "moonshine-base" => SttChoice::MoonshineBase,
                    "parakeet" | "parakeet-tdt" => SttChoice::ParakeetTdt,
                    other => {
                        return Err(format!(
                            "unknown --stt value `{other}` (expected tiny|base|parakeet)"
                        ));
                    }
                };
            }
            "--with-llm" => include_llm = true,
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown setup flag `{other}`")),
        }
    }
    Ok(Mode::Setup {
        soul_dir,
        data_dir,
        stt,
        include_llm,
        dry_run,
    })
}

fn parse_doctor<I>(mut iter: I) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut soul_dir = None;
    let mut data_dir = None;
    let mut llm_url = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "--soul-dir" => {
                soul_dir = Some(PathBuf::from(next_value(&mut iter, "--soul-dir")?));
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(next_value(&mut iter, "--data-dir")?));
            }
            "--llm-url" => {
                llm_url = Some(next_value(&mut iter, "--llm-url")?);
            }
            other => return Err(format!("unknown doctor flag `{other}`")),
        }
    }
    Ok(Mode::Doctor {
        soul_dir,
        data_dir,
        llm_url,
    })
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
                socket = Some(PathBuf::from(next_value(&mut iter, "--socket")?));
            }
            "status" => action = Some(CtlAction::Status),
            "setup-status" => action = Some(CtlAction::SetupStatus),
            "wake" => action = Some(CtlAction::Wake),
            "sleep" => action = Some(CtlAction::Sleep),
            "hibernate" => action = Some(CtlAction::Hibernate),
            "resume" => action = Some(CtlAction::Resume),
            "mute" => action = Some(CtlAction::Mute),
            "unmute" => action = Some(CtlAction::Unmute),
            "reload-soul" => action = Some(CtlAction::ReloadSoul),
            "say" => {
                let parts: Vec<String> = iter.collect();
                let text = parts.join(" ");
                if text.trim().is_empty() {
                    return Err(
                        "ctl say requires text (e.g. `softwaked ctl say \"hello\"`)".to_owned()
                    );
                }
                action = Some(CtlAction::Say(text));
                break;
            }
            other => return Err(format!("unknown ctl command `{other}`")),
        }
    }
    let Some(action) = action else {
        return Err(
            "ctl requires a command (status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|say)"
                .to_owned(),
        );
    };
    Ok(Mode::Ctl { socket, action })
}

fn next_value<I>(iter: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn print_help() {
    println!(
        "\
softwaked - Softwake Phase-1 local voice daemon

USAGE:
  softwaked [status]
  softwaked serve [--socket <path>] [--soul-dir <dir>] [--data-dir <dir>]
                  [--llm-url <url>] [--llm-model <name>] [--llama-bin <path>]
                  [--gguf <path>] [--mock-audio] [--mock-voice]
  softwaked setup [--dry-run] [--with-llm] [--stt tiny|base|parakeet]
                  [--soul-dir <dir>] [--data-dir <dir>]
  softwaked doctor [--soul-dir <dir>] [--data-dir <dir>] [--llm-url <url>]
  softwaked ctl [--socket <path>]
                <status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|say \"...\">
"
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{CtlAction, Mode, parse_args};
    use crate::setup::SttChoice;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_serve_setup_doctor_and_ctl_flags() {
        assert_eq!(parse_args(args(&[])).expect("default"), Mode::Status);

        assert_eq!(
            parse_args(args(&[
                "serve",
                "--socket",
                "/tmp/a.sock",
                "--soul-dir",
                "/tmp/soul",
                "--llm-url",
                "http://127.0.0.1:11434",
                "--mock-audio",
            ]))
            .expect("serve"),
            Mode::Serve {
                socket: Some(PathBuf::from("/tmp/a.sock")),
                soul_dir: Some(PathBuf::from("/tmp/soul")),
                data_dir: None,
                llm_url: Some("http://127.0.0.1:11434".to_owned()),
                llm_model: None,
                llama_bin: None,
                gguf_path: None,
                mock_audio: true,
                mock_voice: false,
            }
        );

        assert_eq!(
            parse_args(args(&["setup", "--dry-run", "--with-llm", "--stt", "base"]))
                .expect("setup"),
            Mode::Setup {
                soul_dir: None,
                data_dir: None,
                stt: SttChoice::MoonshineBase,
                include_llm: true,
                dry_run: true,
            }
        );

        assert_eq!(
            parse_args(args(&["doctor", "--llm-url", "http://127.0.0.1:8080"])).expect("doctor"),
            Mode::Doctor {
                soul_dir: None,
                data_dir: None,
                llm_url: Some("http://127.0.0.1:8080".to_owned()),
            }
        );

        assert_eq!(
            parse_args(args(&[
                "ctl",
                "--socket",
                "/tmp/a.sock",
                "say",
                "hello",
                "world"
            ]))
            .expect("ctl say"),
            Mode::Ctl {
                socket: Some(PathBuf::from("/tmp/a.sock")),
                action: CtlAction::Say("hello world".to_owned()),
            }
        );

        assert!(parse_args(args(&["unknown"])).is_err());
        assert!(parse_args(args(&["ctl"])).is_err());
        assert!(parse_args(args(&["ctl", "say"])).is_err());
    }
}
