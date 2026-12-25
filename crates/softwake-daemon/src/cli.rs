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
use std::process::{Command as ProcessCommand, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use softwake_ipc::{
    Client, Command, DaemonEvent, ServerMessage, Status, VoiceBackend, resolve_socket_path,
};
use softwake_soul::resolve_soul_dir;
use softwake_state::{CooldownConfig, Machine};
use softwake_voice::{
    DevicePoll, GpuBackend, UreqXaiTransport, XaiAuthStatus, current_xai_auth_status,
    delete_xai_tokens, now_unix_ms, poll_device_token, save_xai_tokens, start_device_auth,
    validate_xai_verification_url, validate_xai_voice, xai_auth_path,
};
use tracing_subscriber::EnvFilter;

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
    Backend {
        backend: VoiceBackend,
        voice: Option<String>,
    },
}

#[derive(Debug, PartialEq)]
struct ParsedCli {
    verbosity: u8,
    mode: Mode,
}

#[derive(Debug, PartialEq)]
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
        gpu_backend: Option<GpuBackend>,
        ctx_size: Option<u32>,
        llama_device: Option<String>,
        keep_llm_warm: bool,
        mock_audio: bool,
        mock_voice: bool,
        backend: Option<VoiceBackend>,
        xai_voice: Option<String>,
        no_barge_in: bool,
        barge_in_ms: Option<u32>,
        barge_in_rms: Option<f32>,
        barge_in_threshold: Option<f32>,
        aec_delay_ms: Option<i32>,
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
    LoginXai,
    LogoutXai,
    AuthStatus,
    Ctl {
        socket: Option<PathBuf>,
        action: CtlAction,
    },
}

fn default_log_directive(is_serve: bool, verbosity: u8) -> &'static str {
    if is_serve {
        match verbosity {
            0 => "warn,softwake_daemon=info,softwake_voice=info",
            1 => {
                "info,softwake_daemon=debug,softwake_audio=debug,softwake_voice=debug,softwake_wake=debug"
            }
            _ => {
                "debug,softwake_daemon=trace,softwake_audio=trace,softwake_voice=trace,softwake_wake=trace"
            }
        }
    } else {
        match verbosity {
            0 => "warn",
            1 => "info",
            _ => "debug",
        }
    }
}

fn init_logging(is_serve: bool, verbosity: u8) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(default_log_directive(is_serve, verbosity)));
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(filter)
        .try_init();
}

/// Entry point invoked by `main`.
#[allow(clippy::too_many_lines)]
pub fn execute<I>(args: I) -> ExitCode
where
    I: IntoIterator<Item = String>,
{
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("softwaked: {message}");
            print_help();
            return ExitCode::from(2);
        }
    };

    if !matches!(parsed.mode, Mode::Help) {
        init_logging(matches!(parsed.mode, Mode::Serve { .. }), parsed.verbosity);
    }

    match parsed.mode {
        Mode::Status => {
            let machine = Machine::new(CooldownConfig::default());
            println!("softwaked state: {}", machine.state());
            ExitCode::SUCCESS
        }
        Mode::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        Mode::Serve {
            socket,
            soul_dir,
            data_dir,
            llm_url,
            llm_model,
            llama_bin,
            gguf_path,
            gpu_backend,
            ctx_size,
            llama_device,
            keep_llm_warm,
            mock_audio,
            mock_voice,
            backend,
            xai_voice,
            no_barge_in,
            barge_in_ms,
            barge_in_rms,
            barge_in_threshold,
            aec_delay_ms,
        } => {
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
            if let Some(backend) = gpu_backend {
                opts.gpu_backend = backend;
            }
            if let Some(ctx) = ctx_size {
                opts.ctx_size = ctx;
            }
            if let Some(device) = llama_device {
                opts.llama_device = Some(device);
            }
            opts.keep_llm_warm = keep_llm_warm;
            opts.mock_audio = mock_audio;
            opts.mock_voice = mock_voice;
            if let Some(b) = backend {
                opts.backend = b;
            }
            if let Some(voice) = xai_voice {
                opts.xai_voice = voice;
            }
            if no_barge_in {
                opts.barge_in.enabled = false;
            }
            if let Some(ms) = barge_in_ms {
                opts.barge_in.hold_ms = ms;
            }
            if let Some(rms) = barge_in_rms {
                opts.barge_in.min_rms = rms;
            }
            if let Some(threshold) = barge_in_threshold {
                opts.barge_in.vad_threshold = threshold;
            }
            if let Some(delay) = aec_delay_ms {
                opts.barge_in.aec_delay_ms = Some(delay);
            }

            match serve::run(&opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    ExitCode::from(1)
                }
            }
        }
        Mode::Setup {
            soul_dir,
            data_dir,
            stt,
            include_llm,
            dry_run,
        } => {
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
        Mode::Doctor {
            soul_dir,
            data_dir,
            llm_url,
        } => {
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
        Mode::LoginXai => run_login_xai(),
        Mode::LogoutXai => run_logout_xai(),
        Mode::AuthStatus => run_auth_status(),
        Mode::Ctl { socket, action } => run_ctl(socket.as_deref(), &action),
    }
}

fn run_login_xai() -> ExitCode {
    let transport = UreqXaiTransport::new();
    let start = match start_device_auth(&transport, now_unix_ms()) {
        Ok(start) => start,
        Err(err) => {
            eprintln!("softwaked login xai: {err}");
            return ExitCode::from(1);
        }
    };

    println!("Sign in to xAI (device code):");
    println!("  Code : {}", start.user_code);
    println!("  URL  : {}", start.verification_url);
    if try_open_browser(&start.verification_url) {
        println!("Opened browser for xAI authorization.");
    } else {
        println!("Open the URL above in your browser and confirm the code.");
    }
    println!("Waiting for authorization...");

    let mut interval_sec = start.interval_sec.max(1);
    loop {
        if now_unix_ms() >= start.expires_at_ms {
            eprintln!("softwaked login xai: device code expired before sign-in completed.");
            return ExitCode::from(1);
        }
        thread::sleep(Duration::from_secs(interval_sec));

        match poll_device_token(&transport, &start.device_code, interval_sec, now_unix_ms()) {
            Ok(
                DevicePoll::Pending { interval_sec: next }
                | DevicePoll::SlowDown { interval_sec: next },
            ) => {
                interval_sec = next.max(1);
            }
            Ok(DevicePoll::Tokens(tokens)) => {
                let path = xai_auth_path();
                if let Err(err) = save_xai_tokens(&path, &tokens) {
                    eprintln!("softwaked login xai: failed to save credentials: {err}");
                    return ExitCode::from(1);
                }
                println!("Signed in to xAI. Credentials saved to {}", path.display());
                return ExitCode::SUCCESS;
            }
            Ok(DevicePoll::Denied { message } | DevicePoll::Expired { message }) => {
                eprintln!("softwaked login xai: {message}");
                return ExitCode::from(1);
            }
            Err(err) => {
                eprintln!("softwaked login xai: {err}");
                return ExitCode::from(1);
            }
        }
    }
}

fn try_open_browser(url: &str) -> bool {
    if validate_xai_verification_url(url).is_err() {
        return false;
    }
    #[cfg(target_os = "macos")]
    let spawn = ProcessCommand::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let spawn = ProcessCommand::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn = ProcessCommand::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    spawn.is_ok()
}

fn run_logout_xai() -> ExitCode {
    let path = xai_auth_path();
    match delete_xai_tokens(&path) {
        Ok(true) => {
            println!("Signed out of xAI (removed {}).", path.display());
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!(
                "Already signed out of xAI (no credentials at {}).",
                path.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("softwaked logout xai: {err}");
            ExitCode::from(1)
        }
    }
}

fn run_auth_status() -> ExitCode {
    let path = xai_auth_path();
    match current_xai_auth_status() {
        XaiAuthStatus::SignedInOAuth {
            needs_refresh,
            has_refresh_token,
            ..
        } => {
            let state = if needs_refresh && has_refresh_token {
                "signed-in (OAuth; refresh pending on next wake)"
            } else if needs_refresh {
                "expired (OAuth; run `softwaked login xai`)"
            } else {
                "signed-in (OAuth)"
            };
            println!("xAI: {state} [{}]", path.display());
        }
        XaiAuthStatus::ApiKeyEnv => {
            println!("xAI: signed-in (XAI_API_KEY env)");
        }
        XaiAuthStatus::NotSignedIn => {
            println!("xAI: not signed in (run `softwaked login xai` or set XAI_API_KEY)");
        }
    }
    ExitCode::SUCCESS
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
        CtlAction::Backend { backend, voice } => client.set_backend(*backend, voice.clone()),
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
    let voice = if status.backend == VoiceBackend::XaiS2s {
        format!(" voice={}", status.xai_voice)
    } else {
        String::new()
    };
    match status.detail.as_deref() {
        Some(detail) => format!(
            "state={} phase={} backend={}{voice} {capture}{mute} ({detail})",
            status.state, status.turn_phase, status.backend
        ),
        None => format!(
            "state={} phase={} backend={}{voice} {capture}{mute}",
            status.state, status.turn_phase, status.backend
        ),
    }
}

fn parse_verbose_flag(arg: &str) -> Option<u8> {
    if arg == "--verbose" {
        return Some(1);
    }
    if let Some(rest) = arg.strip_prefix('-') {
        if !rest.is_empty() && rest.bytes().all(|b| b == b'v') {
            return Some(u8::try_from(rest.len()).unwrap_or(u8::MAX));
        }
    }
    None
}

fn parse_args<I>(args: I) -> Result<ParsedCli, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut verbosity: u8 = 0;

    let subcommand = loop {
        let Some(next) = iter.next() else {
            return Ok(ParsedCli {
                verbosity,
                mode: Mode::Status,
            });
        };
        if let Some(inc) = parse_verbose_flag(&next) {
            verbosity = verbosity.saturating_add(inc);
            continue;
        }
        break next;
    };

    let mode = match subcommand.as_str() {
        "-h" | "--help" | "help" => Mode::Help,
        "status" => {
            for extra in iter {
                if let Some(inc) = parse_verbose_flag(&extra) {
                    verbosity = verbosity.saturating_add(inc);
                } else {
                    return Err(format!("unexpected argument `{extra}`"));
                }
            }
            Mode::Status
        }
        "serve" => parse_serve(iter, &mut verbosity)?,
        "setup" => parse_setup(iter, &mut verbosity)?,
        "doctor" => parse_doctor(iter, &mut verbosity)?,
        "login" => parse_login(iter, &mut verbosity)?,
        "logout" => parse_logout(iter, &mut verbosity)?,
        "auth" => parse_auth(iter, &mut verbosity)?,
        "ctl" => parse_ctl(iter, &mut verbosity)?,
        other => return Err(format!("unknown subcommand `{other}`")),
    };

    Ok(ParsedCli { verbosity, mode })
}

#[allow(clippy::too_many_lines)]
fn parse_serve<I>(mut iter: I, verbosity: &mut u8) -> Result<Mode, String>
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
    let mut gpu_backend = None;
    let mut ctx_size = None;
    let mut llama_device = None;
    let mut keep_llm_warm = false;
    let mut mock_audio = false;
    let mut mock_voice = false;
    let mut backend = None;
    let mut xai_voice = None;
    let mut no_barge_in = false;
    let mut hold_ms = None;
    let mut min_rms = None;
    let mut barge_in_threshold = None;
    let mut aec_delay_ms = None;

    while let Some(arg) = iter.next() {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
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
            "--gpu-backend" => {
                let value = next_value(&mut iter, "--gpu-backend")?;
                gpu_backend = Some(match value.to_ascii_lowercase().as_str() {
                    "auto" => GpuBackend::Auto,
                    "vulkan" => GpuBackend::Vulkan,
                    "metal" => GpuBackend::Metal,
                    "cpu" => GpuBackend::Cpu,
                    _ => {
                        return Err(format!(
                            "unknown --gpu-backend value `{value}` (expected auto|vulkan|metal|cpu)"
                        ));
                    }
                });
            }
            "--ctx-size" => {
                let raw = next_value(&mut iter, "--ctx-size")?;
                let parsed = raw.parse::<u32>().map_err(|_| {
                    format!("invalid --ctx-size value `{raw}` (expected positive integer)")
                })?;
                if parsed == 0 {
                    return Err("--ctx-size must be greater than 0".to_owned());
                }
                ctx_size = Some(parsed);
            }
            "--llama-device" => {
                llama_device = Some(next_value(&mut iter, "--llama-device")?);
            }
            "--keep-llm-warm" => keep_llm_warm = true,
            "--mock-audio" => mock_audio = true,
            "--mock-voice" => mock_voice = true,
            "--backend" => {
                let raw = next_value(&mut iter, "--backend")?;
                let parsed = VoiceBackend::parse(&raw).ok_or_else(|| {
                    format!("unknown --backend value `{raw}` (expected local|xai-s2s)")
                })?;
                backend = Some(parsed);
            }
            "--xai-voice" => {
                let raw = next_value(&mut iter, "--xai-voice")?;
                let validated = validate_xai_voice(&raw).map_err(|err| err.to_string())?;
                xai_voice = Some(validated);
            }
            "--no-barge-in" => no_barge_in = true,
            "--barge-in-ms" => {
                let raw = next_value(&mut iter, "--barge-in-ms")?;
                let parsed = raw.parse::<u32>().map_err(|_| {
                    format!("invalid --barge-in-ms value `{raw}` (expected integer in 50..=5000)")
                })?;
                if !(50..=5000).contains(&parsed) {
                    return Err(format!(
                        "--barge-in-ms value `{parsed}` out of range (expected 50..=5000)"
                    ));
                }
                hold_ms = Some(parsed);
            }
            "--barge-in-rms" => {
                let raw = next_value(&mut iter, "--barge-in-rms")?;
                let parsed = raw.parse::<f32>().map_err(|_| {
                    format!("invalid --barge-in-rms value `{raw}` (expected float in 0.0..=1.0)")
                })?;
                if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
                    return Err(format!(
                        "--barge-in-rms value `{raw}` out of range (expected 0.0..=1.0)"
                    ));
                }
                min_rms = Some(parsed);
            }
            "--barge-in-threshold" => {
                let raw = next_value(&mut iter, "--barge-in-threshold")?;
                let parsed = raw.parse::<f32>().map_err(|_| {
                    format!(
                        "invalid --barge-in-threshold value `{raw}` (expected float in 0.0..=1.0)"
                    )
                })?;
                if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
                    return Err(format!(
                        "--barge-in-threshold value `{raw}` out of range (expected 0.0..=1.0)"
                    ));
                }
                barge_in_threshold = Some(parsed);
            }
            "--aec-delay-ms" => {
                let raw = next_value(&mut iter, "--aec-delay-ms")?;
                let parsed = raw.parse::<i32>().map_err(|_| {
                    format!("invalid --aec-delay-ms value `{raw}` (expected integer in 0..=600)")
                })?;
                if !(0..=600).contains(&parsed) {
                    return Err(format!(
                        "--aec-delay-ms value `{parsed}` out of range (expected 0..=600)"
                    ));
                }
                aec_delay_ms = Some(parsed);
            }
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
        gpu_backend,
        ctx_size,
        llama_device,
        keep_llm_warm,
        mock_audio,
        mock_voice,
        backend,
        xai_voice,
        no_barge_in,
        barge_in_ms: hold_ms,
        barge_in_rms: min_rms,
        barge_in_threshold,
        aec_delay_ms,
    })
}

fn parse_setup<I>(mut iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut soul_dir = None;
    let mut data_dir = None;
    let mut stt = SttChoice::MoonshineTiny;
    let mut include_llm = false;
    let mut dry_run = false;

    while let Some(arg) = iter.next() {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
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

fn parse_doctor<I>(mut iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut soul_dir = None;
    let mut data_dir = None;
    let mut llm_url = None;

    while let Some(arg) = iter.next() {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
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

fn parse_login<I>(iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut provider = None;
    for arg in iter {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "xai" if provider.is_none() => provider = Some("xai"),
            other => {
                return Err(format!(
                    "unknown login argument `{other}` (expected `softwaked login xai`)"
                ));
            }
        }
    }
    if provider == Some("xai") {
        Ok(Mode::LoginXai)
    } else {
        Err("login requires a provider (e.g. `softwaked login xai`)".to_owned())
    }
}

fn parse_logout<I>(iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut provider = None;
    for arg in iter {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "xai" if provider.is_none() => provider = Some("xai"),
            other => {
                return Err(format!(
                    "unknown logout argument `{other}` (expected `softwaked logout xai`)"
                ));
            }
        }
    }
    if provider == Some("xai") {
        Ok(Mode::LogoutXai)
    } else {
        Err("logout requires a provider (e.g. `softwaked logout xai`)".to_owned())
    }
}

fn parse_auth<I>(iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut sub = None;
    for arg in iter {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(Mode::Help),
            "status" if sub.is_none() => sub = Some("status"),
            other => {
                return Err(format!(
                    "unknown auth command `{other}` (expected `softwaked auth status`)"
                ));
            }
        }
    }
    if sub == Some("status") {
        Ok(Mode::AuthStatus)
    } else {
        Err("auth requires a subcommand (e.g. `softwaked auth status`)".to_owned())
    }
}

fn parse_ctl<I>(mut iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let mut socket = None;
    let mut action = None;
    while let Some(arg) = iter.next() {
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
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
            "backend" => {
                let raw = next_value(&mut iter, "backend")?;
                let backend = VoiceBackend::parse(&raw).ok_or_else(|| {
                    format!("unknown ctl backend `{raw}` (expected local|xai-s2s)")
                })?;
                let mut voice = None;
                while let Some(flag) = iter.next() {
                    if let Some(inc) = parse_verbose_flag(&flag) {
                        *verbosity = verbosity.saturating_add(inc);
                        continue;
                    }
                    match flag.as_str() {
                        "--voice" | "--xai-voice" => {
                            let v = next_value(&mut iter, &flag)?;
                            voice = Some(validate_xai_voice(&v).map_err(|err| err.to_string())?);
                        }
                        "--socket" => {
                            socket = Some(PathBuf::from(next_value(&mut iter, "--socket")?));
                        }
                        other => {
                            return Err(format!("unknown ctl backend flag `{other}`"));
                        }
                    }
                }
                action = Some(CtlAction::Backend { backend, voice });
                break;
            }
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
            "ctl requires a command (status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|backend|say)"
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
  softwaked [-v|-vv|--verbose] [status]
  softwaked [-v|-vv|--verbose] serve [--socket <path>] [--soul-dir <dir>] [--data-dir <dir>]
                  [--backend local|xai-s2s] [--xai-voice eve|ara|leo|rex|sal]
                  [--llm-url <url>] [--llm-model <name>] [--llama-bin <path>]
                  [--gguf <path>] [--gpu-backend auto|vulkan|metal|cpu]
                  [--ctx-size <n>] [--llama-device <name>] [--keep-llm-warm]
                  [--no-barge-in] [--barge-in-ms <50..5000>] [--barge-in-rms <0.0..1.0>]
                  [--barge-in-threshold <0.0..1.0>] [--aec-delay-ms <0..600>]
                  [--mock-audio] [--mock-voice] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] login xai
  softwaked [-v|-vv|--verbose] logout xai
  softwaked [-v|-vv|--verbose] auth status
  softwaked [-v|-vv|--verbose] setup [--dry-run] [--with-llm] [--stt tiny|base|parakeet]
                  [--soul-dir <dir>] [--data-dir <dir>] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] doctor [--soul-dir <dir>] [--data-dir <dir>]
                  [--llm-url <url>] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] ctl [--socket <path>] [-v|-vv|--verbose]
                <status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|backend <local|xai-s2s> [--voice <name>]|say \"...\">
"
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use softwake_ipc::VoiceBackend;
    use softwake_voice::GpuBackend;

    use super::{CtlAction, Mode, ParsedCli, default_log_directive, parse_args};
    use crate::setup::SttChoice;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parses_serve_setup_doctor_and_ctl_flags() {
        assert_eq!(
            parse_args(args(&[])).expect("default"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Status,
            }
        );

        assert_eq!(
            parse_args(args(&[
                "serve",
                "--socket",
                "/tmp/a.sock",
                "--soul-dir",
                "/tmp/soul",
                "--llm-url",
                "http://127.0.0.1:11434",
                "--gpu-backend",
                "vulkan",
                "--ctx-size",
                "8192",
                "--llama-device",
                "Vulkan0",
                "--keep-llm-warm",
                "--mock-audio",
            ]))
            .expect("serve"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Serve {
                    socket: Some(PathBuf::from("/tmp/a.sock")),
                    soul_dir: Some(PathBuf::from("/tmp/soul")),
                    data_dir: None,
                    llm_url: Some("http://127.0.0.1:11434".to_owned()),
                    llm_model: None,
                    llama_bin: None,
                    gguf_path: None,
                    gpu_backend: Some(GpuBackend::Vulkan),
                    ctx_size: Some(8192),
                    llama_device: Some("Vulkan0".to_owned()),
                    keep_llm_warm: true,
                    mock_audio: true,
                    mock_voice: false,
                    backend: None,
                    xai_voice: None,
                    no_barge_in: false,
                    barge_in_ms: None,
                    barge_in_rms: None,
                    barge_in_threshold: None,
                    aec_delay_ms: None,
                },
            }
        );

        assert_eq!(
            parse_args(args(&[
                "serve",
                "--backend",
                "xai-s2s",
                "--xai-voice",
                "ARA",
            ]))
            .expect("serve xai"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Serve {
                    socket: None,
                    soul_dir: None,
                    data_dir: None,
                    llm_url: None,
                    llm_model: None,
                    llama_bin: None,
                    gguf_path: None,
                    gpu_backend: None,
                    ctx_size: None,
                    llama_device: None,
                    keep_llm_warm: false,
                    mock_audio: false,
                    mock_voice: false,
                    backend: Some(VoiceBackend::XaiS2s),
                    xai_voice: Some("ara".to_owned()),
                    no_barge_in: false,
                    barge_in_ms: None,
                    barge_in_rms: None,
                    barge_in_threshold: None,
                    aec_delay_ms: None,
                },
            }
        );

        assert_eq!(
            parse_args(args(&["login", "xai"])).expect("login xai"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::LoginXai,
            }
        );
        assert_eq!(
            parse_args(args(&["logout", "xai"])).expect("logout xai"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::LogoutXai,
            }
        );
        assert_eq!(
            parse_args(args(&["auth", "status"])).expect("auth status"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::AuthStatus,
            }
        );
        assert_eq!(
            parse_args(args(&["ctl", "backend", "xai-s2s", "--voice", "Rex"]))
                .expect("ctl backend"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Ctl {
                    socket: None,
                    action: CtlAction::Backend {
                        backend: VoiceBackend::XaiS2s,
                        voice: Some("rex".to_owned()),
                    },
                },
            }
        );

        assert_eq!(
            parse_args(args(&["setup", "--dry-run", "--with-llm", "--stt", "base"]))
                .expect("setup"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Setup {
                    soul_dir: None,
                    data_dir: None,
                    stt: SttChoice::MoonshineBase,
                    include_llm: true,
                    dry_run: true,
                },
            }
        );

        assert_eq!(
            parse_args(args(&["doctor", "--llm-url", "http://127.0.0.1:8080"])).expect("doctor"),
            ParsedCli {
                verbosity: 0,
                mode: Mode::Doctor {
                    soul_dir: None,
                    data_dir: None,
                    llm_url: Some("http://127.0.0.1:8080".to_owned()),
                },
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
            ParsedCli {
                verbosity: 0,
                mode: Mode::Ctl {
                    socket: Some(PathBuf::from("/tmp/a.sock")),
                    action: CtlAction::Say("hello world".to_owned()),
                },
            }
        );

        assert!(parse_args(args(&["unknown"])).is_err());
        assert!(parse_args(args(&["ctl"])).is_err());
        assert!(parse_args(args(&["ctl", "say"])).is_err());
        assert!(parse_args(args(&["serve", "--gpu-backend", "cuda"])).is_err());
        assert!(parse_args(args(&["serve", "--ctx-size", "0"])).is_err());
        assert!(parse_args(args(&["serve", "--ctx-size", "abc"])).is_err());
        assert!(parse_args(args(&["serve", "--backend", "cloud"])).is_err());
        assert!(parse_args(args(&["serve", "--xai-voice", "bogus"])).is_err());
        assert!(parse_args(args(&["login"])).is_err());
        assert!(parse_args(args(&["logout", "other"])).is_err());
        assert!(parse_args(args(&["auth", "revoke"])).is_err());
    }

    #[test]
    fn parses_verbose_flags_before_and_after_subcommands() {
        let before = parse_args(args(&["-v", "serve"])).expect("-v serve");
        assert_eq!(before.verbosity, 1);
        assert!(matches!(before.mode, Mode::Serve { .. }));

        let after_long = parse_args(args(&["serve", "--verbose"])).expect("serve --verbose");
        assert_eq!(after_long.verbosity, 1);

        let double_after = parse_args(args(&["serve", "-vv"])).expect("serve -vv");
        assert_eq!(double_after.verbosity, 2);

        let combined = parse_args(args(&["-v", "serve", "--verbose", "-v"])).expect("combined");
        assert_eq!(combined.verbosity, 3);

        let setup_v = parse_args(args(&["setup", "-v", "--dry-run"])).expect("setup -v");
        assert_eq!(setup_v.verbosity, 1);

        let doctor_vv = parse_args(args(&["-vv", "doctor"])).expect("-vv doctor");
        assert_eq!(doctor_vv.verbosity, 2);

        let ctl_v = parse_args(args(&["ctl", "-v", "status"])).expect("ctl -v status");
        assert_eq!(ctl_v.verbosity, 1);
        assert_eq!(
            ctl_v.mode,
            Mode::Ctl {
                socket: None,
                action: CtlAction::Status,
            }
        );
    }

    #[test]
    fn default_log_directives_match_serve_and_command_verbosity_levels() {
        assert_eq!(
            default_log_directive(true, 0),
            "warn,softwake_daemon=info,softwake_voice=info"
        );
        assert_eq!(
            default_log_directive(true, 1),
            "info,softwake_daemon=debug,softwake_audio=debug,softwake_voice=debug,softwake_wake=debug"
        );
        assert_eq!(
            default_log_directive(true, 2),
            "debug,softwake_daemon=trace,softwake_audio=trace,softwake_voice=trace,softwake_wake=trace"
        );
        assert_eq!(
            default_log_directive(true, 4),
            "debug,softwake_daemon=trace,softwake_audio=trace,softwake_voice=trace,softwake_wake=trace"
        );

        assert_eq!(default_log_directive(false, 0), "warn");
        assert_eq!(default_log_directive(false, 1), "info");
        assert_eq!(default_log_directive(false, 2), "debug");
    }

    #[test]
    fn parses_and_validates_barge_in_and_aec_delay_flags() {
        let parsed = parse_args(args(&[
            "serve",
            "--no-barge-in",
            "--barge-in-ms",
            "450",
            "--barge-in-rms",
            "0.05",
            "--barge-in-threshold",
            "0.8",
            "--aec-delay-ms",
            "60",
        ]))
        .expect("valid barge-in flags");

        assert_eq!(
            parsed,
            ParsedCli {
                verbosity: 0,
                mode: Mode::Serve {
                    socket: None,
                    soul_dir: None,
                    data_dir: None,
                    llm_url: None,
                    llm_model: None,
                    llama_bin: None,
                    gguf_path: None,
                    gpu_backend: None,
                    ctx_size: None,
                    llama_device: None,
                    keep_llm_warm: false,
                    mock_audio: false,
                    mock_voice: false,
                    backend: None,
                    xai_voice: None,
                    no_barge_in: true,
                    barge_in_ms: Some(450),
                    barge_in_rms: Some(0.05),
                    barge_in_threshold: Some(0.8),
                    aec_delay_ms: Some(60),
                },
            }
        );

        // Boundary values accepted.
        assert!(parse_args(args(&["serve", "--barge-in-ms", "50"])).is_ok());
        assert!(parse_args(args(&["serve", "--barge-in-ms", "5000"])).is_ok());
        assert!(parse_args(args(&["serve", "--barge-in-rms", "0.0"])).is_ok());
        assert!(parse_args(args(&["serve", "--barge-in-rms", "1.0"])).is_ok());
        assert!(parse_args(args(&["serve", "--barge-in-threshold", "0.0"])).is_ok());
        assert!(parse_args(args(&["serve", "--barge-in-threshold", "1.0"])).is_ok());
        assert!(parse_args(args(&["serve", "--aec-delay-ms", "0"])).is_ok());
        assert!(parse_args(args(&["serve", "--aec-delay-ms", "600"])).is_ok());

        // Out-of-range and malformed values rejected.
        assert!(parse_args(args(&["serve", "--barge-in-ms", "49"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-ms", "5001"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-ms", "abc"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-rms", "-0.01"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-rms", "1.01"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-rms", "NaN"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-threshold", "-0.1"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-threshold", "1.5"])).is_err());
        assert!(parse_args(args(&["serve", "--barge-in-threshold", "inf"])).is_err());
        assert!(parse_args(args(&["serve", "--aec-delay-ms", "-1"])).is_err());
        assert!(parse_args(args(&["serve", "--aec-delay-ms", "601"])).is_err());
        assert!(parse_args(args(&["serve", "--aec-delay-ms", "nope"])).is_err());
    }
}
