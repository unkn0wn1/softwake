//! Command line for `softwaked` (Phase-1 local voice daemon).
//!
//! Subcommands:
//! - `softwaked` / `softwaked status`: print initial state (`sleep`)
//! - `softwaked serve [options]`: run the event-driven actor daemon + push IPC server
//! - `softwaked setup [options]`: download missing Phase-1 ONNX/GGUF models + default soul pack
//! - `softwaked doctor [options]`: run hardware, AEC3, model, and llama-server diagnostics
//! - `softwaked ctl [--socket <path>] <status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|say "...">`
//! - `softwaked --help`

use std::io::{self, BufRead, Write};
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
    DevicePoll, GpuBackend, ProviderKeyId, ProviderKeySource, UreqXaiTransport, XaiAuthStatus,
    all_provider_key_statuses, current_xai_auth_status, delete_xai_tokens, now_unix_ms,
    poll_device_token, provider_key_status, provider_keys_path, remove_key, save_xai_tokens,
    set_key, start_device_auth, system_env_lookup, validate_xai_verification_url,
    validate_xai_voice, xai_auth_path,
};
use softwake_wake::DefaultPhrases;
use tracing_subscriber::EnvFilter;

use crate::audio_loop::BargeInConfig;
use crate::cascaded::provider_key_source_str;
use crate::config::{
    PersistedBargeInConfig, PersistedCascadedConfig, PersistedPhrasesConfig, PersistedToolsConfig,
    UserConfig, default_config_path, load_from as load_config_from, validate_barge_in,
    validate_cascaded, validate_phrases, validate_tools,
};
use crate::doctor::{DoctorOptions, format_doctor_report, run_doctor};
use crate::serve::{self, ServeOptions};
use crate::setup::{DEFAULT_LLM_URL, SetupOptions, SttChoice, format_setup_report, run_setup};

#[derive(Debug, PartialEq, Eq)]
enum KeysAction {
    Status,
    Set {
        provider: ProviderKeyId,
        from_stdin: bool,
    },
    Remove {
        provider: ProviderKeyId,
    },
}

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
#[allow(
    clippy::large_enum_variant,
    reason = "CLI Mode is constructed once per process invocation"
)]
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
        barge_in_enabled: Option<bool>,
        barge_in_ms: Option<u32>,
        barge_in_rms: Option<f32>,
        barge_in_threshold: Option<f32>,
        aec_delay_ms: Option<i32>,
        wake_phrases: Vec<String>,
        sleep_phrases: Vec<String>,
        hibernate_phrases: Vec<String>,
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
    Keys {
        action: KeysAction,
    },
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
            barge_in_enabled,
            barge_in_ms,
            barge_in_rms,
            barge_in_threshold,
            aec_delay_ms,
            wake_phrases,
            sleep_phrases,
            hibernate_phrases,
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
            if let Some(voice) = xai_voice {
                opts.xai_voice = voice;
            }

            let config_path = default_config_path();
            opts.config_path.clone_from(&config_path);
            let resolved = match resolve_serve_settings(
                config_path.as_deref(),
                backend,
                barge_in_enabled,
                barge_in_ms,
                barge_in_rms,
                barge_in_threshold,
                aec_delay_ms,
                &wake_phrases,
                &sleep_phrases,
                &hibernate_phrases,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    eprintln!("softwaked: {error}");
                    return ExitCode::from(2);
                }
            };
            opts.backend = resolved.backend;
            opts.barge_in = resolved.barge_in;
            opts.phrases = resolved.phrases;
            opts.tools = resolved.tools;
            opts.cascaded = resolved.cascaded;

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
        Mode::Keys { action } => run_keys(&action),
        Mode::Ctl { socket, action } => run_ctl(socket.as_deref(), &action),
    }
}

fn run_keys(action: &KeysAction) -> ExitCode {
    let keys_path = provider_keys_path();
    let xai_path = xai_auth_path();
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    run_keys_with_io(
        action,
        &keys_path,
        &xai_path,
        system_env_lookup,
        &mut reader,
        &mut stdout,
        &mut stderr,
    )
}

fn run_keys_with_io<F>(
    action: &KeysAction,
    keys_path: &Path,
    xai_auth_file: &Path,
    env_lookup: F,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
) -> ExitCode
where
    F: Fn(&str) -> Option<String>,
{
    match action {
        KeysAction::Status => {
            let statuses = all_provider_key_statuses(keys_path, xai_auth_file, &env_lookup);
            for status in statuses {
                if status.configured {
                    let _ = writeln!(
                        out,
                        "{:<11}: configured ({})",
                        status.provider.as_str(),
                        provider_key_source_str(status.source)
                    );
                } else {
                    let _ = writeln!(out, "{:<11}: not configured", status.provider.as_str());
                }
            }
            ExitCode::SUCCESS
        }
        KeysAction::Set {
            provider,
            from_stdin,
        } => {
            if !*from_stdin {
                let _ = write!(
                    err_out,
                    "Enter {} API key (press Enter to save): ",
                    provider.as_str()
                );
                let _ = err_out.flush();
            }
            let mut raw = String::new();
            if let Err(err) = input.read_line(&mut raw) {
                let _ = writeln!(err_out, "softwaked keys set: failed to read stdin: {err}");
                return ExitCode::from(1);
            }
            let trimmed = raw.trim_end_matches(['\r', '\n']);
            if let Err(err) = set_key(keys_path, *provider, trimmed) {
                let _ = writeln!(err_out, "softwaked keys set {}: {err}", provider.as_str());
                return ExitCode::from(1);
            }
            let effective = provider_key_status(keys_path, xai_auth_file, *provider, &env_lookup);
            let _ = writeln!(
                out,
                "Saved API key for {} -> configured ({}) [{}]",
                provider.as_str(),
                provider_key_source_str(effective.source),
                keys_path.display()
            );
            ExitCode::SUCCESS
        }
        KeysAction::Remove { provider } => match remove_key(keys_path, *provider) {
            Ok(removed) => {
                let effective =
                    provider_key_status(keys_path, xai_auth_file, *provider, &env_lookup);
                let suffix = match effective.source {
                    ProviderKeySource::Env => {
                        format!("still configured (env: {})", provider.env_var())
                    }
                    ProviderKeySource::OAuth => "still configured (oauth)".to_owned(),
                    ProviderKeySource::File => "still configured (file)".to_owned(),
                    ProviderKeySource::None => "not configured".to_owned(),
                };
                if removed {
                    let _ = writeln!(
                        out,
                        "Removed saved API key for {} ({suffix}).",
                        provider.as_str()
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "No saved API key for {} ({suffix}).",
                        provider.as_str()
                    );
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                let _ = writeln!(
                    err_out,
                    "softwaked keys remove {}: {err}",
                    provider.as_str()
                );
                ExitCode::from(1)
            }
        },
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
        "keys" => parse_keys(iter, &mut verbosity)?,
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
    let mut barge_in_enabled = None;
    let mut hold_ms = None;
    let mut min_rms = None;
    let mut barge_in_threshold = None;
    let mut aec_delay_ms = None;
    let mut wake_phrases = Vec::new();
    let mut sleep_phrases = Vec::new();
    let mut hibernate_phrases = Vec::new();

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
                    format!("unknown --backend value `{raw}` (expected local|cascaded|xai-s2s)")
                })?;
                backend = Some(parsed);
            }
            "--xai-voice" => {
                let raw = next_value(&mut iter, "--xai-voice")?;
                let validated = validate_xai_voice(&raw).map_err(|err| err.to_string())?;
                xai_voice = Some(validated);
            }
            "--no-barge-in" => barge_in_enabled = Some(false),
            "--barge-in" => barge_in_enabled = Some(true),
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
            "--wake-phrase" => {
                wake_phrases.push(next_value(&mut iter, "--wake-phrase")?);
            }
            "--sleep-phrase" => {
                sleep_phrases.push(next_value(&mut iter, "--sleep-phrase")?);
            }
            "--hibernate-phrase" => {
                hibernate_phrases.push(next_value(&mut iter, "--hibernate-phrase")?);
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
        barge_in_enabled,
        barge_in_ms: hold_ms,
        barge_in_rms: min_rms,
        barge_in_threshold,
        aec_delay_ms,
        wake_phrases,
        sleep_phrases,
        hibernate_phrases,
    })
}

struct ResolvedServeSettings {
    backend: VoiceBackend,
    barge_in: BargeInConfig,
    phrases: DefaultPhrases,
    tools: PersistedToolsConfig,
    cascaded: PersistedCascadedConfig,
}

/// Resolve effective startup backend, barge-in, phrases, tools, and cascaded settings
/// with precedence: `UserConfig::default()` -> persisted `config.json` -> explicit CLI overrides.
///
/// Invalid persisted values log a warning and fall back to defaults rather than
/// crashing daemon boot; invalid CLI overrides return a crisp error.
#[allow(clippy::too_many_arguments)]
fn resolve_serve_settings(
    config_path: Option<&Path>,
    cli_backend: Option<VoiceBackend>,
    barge_in_enabled: Option<bool>,
    hold_ms: Option<u32>,
    min_rms: Option<f32>,
    vad_threshold: Option<f32>,
    aec_delay_ms: Option<i32>,
    wake_phrases: &[String],
    sleep_phrases: &[String],
    hibernate_phrases: &[String],
) -> Result<ResolvedServeSettings, String> {
    let loaded = match config_path {
        Some(path) => match load_config_from(path) {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to load persisted config.json; falling back to defaults"
                );
                UserConfig::default()
            }
        },
        None => UserConfig::default(),
    };

    let backend = cli_backend
        .or(loaded.backend)
        .unwrap_or(VoiceBackend::Local);

    let mut persisted_barge_in = match validate_barge_in(&loaded.barge_in) {
        Ok(()) => loaded.barge_in,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "invalid barge_in in persisted config.json; falling back to defaults"
            );
            PersistedBargeInConfig::default()
        }
    };

    let mut persisted_phrases = match validate_phrases(&loaded.phrases) {
        Ok(_) => loaded.phrases,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "invalid phrases in persisted config.json; falling back to defaults"
            );
            PersistedPhrasesConfig::default()
        }
    };

    let persisted_tools = match validate_tools(&loaded.tools) {
        Ok(()) => loaded.tools,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "invalid tools in persisted config.json; falling back to defaults"
            );
            PersistedToolsConfig::default()
        }
    };

    let normalized_cascaded = loaded.cascaded.normalized();
    let persisted_cascaded = match validate_cascaded(&normalized_cascaded) {
        Ok(()) => normalized_cascaded,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "invalid cascaded settings in persisted config.json; falling back to defaults"
            );
            PersistedCascadedConfig::default()
        }
    };

    // Layer 3: Explicit CLI overrides.
    if let Some(enabled) = barge_in_enabled {
        persisted_barge_in.enabled = enabled;
    }
    if let Some(ms) = hold_ms {
        persisted_barge_in.hold_ms = ms;
    }
    if let Some(rms) = min_rms {
        persisted_barge_in.min_rms = rms;
    }
    if let Some(threshold) = vad_threshold {
        persisted_barge_in.vad_threshold = threshold;
    }
    if let Some(delay) = aec_delay_ms {
        persisted_barge_in.aec_delay_ms = Some(delay);
    }
    validate_barge_in(&persisted_barge_in)?;

    if !wake_phrases.is_empty() {
        persisted_phrases.wake = wake_phrases.to_vec();
    }
    if !sleep_phrases.is_empty() {
        persisted_phrases.sleep = sleep_phrases.to_vec();
    }
    if !hibernate_phrases.is_empty() {
        persisted_phrases.hibernate = hibernate_phrases.to_vec();
    }
    let validated_phrases = validate_phrases(&persisted_phrases)?;

    Ok(ResolvedServeSettings {
        backend,
        barge_in: persisted_barge_in.to_runtime(),
        phrases: validated_phrases,
        tools: persisted_tools,
        cascaded: persisted_cascaded,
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

fn parse_keys<I>(mut iter: I, verbosity: &mut u8) -> Result<Mode, String>
where
    I: Iterator<Item = String>,
{
    let sub = loop {
        let Some(arg) = iter.next() else {
            return Err(
                "keys requires a subcommand (`softwaked keys status|set <provider> [--stdin]|remove <provider>`)"
                    .to_owned(),
            );
        };
        if let Some(inc) = parse_verbose_flag(&arg) {
            *verbosity = verbosity.saturating_add(inc);
            continue;
        }
        break arg;
    };

    match sub.as_str() {
        "-h" | "--help" => Ok(Mode::Help),
        "status" => {
            for extra in iter {
                if let Some(inc) = parse_verbose_flag(&extra) {
                    *verbosity = verbosity.saturating_add(inc);
                } else {
                    return Err(format!("unexpected keys status argument `{extra}`"));
                }
            }
            Ok(Mode::Keys {
                action: KeysAction::Status,
            })
        }
        "set" => {
            let mut provider: Option<ProviderKeyId> = None;
            let mut from_stdin = false;
            for arg in iter {
                if let Some(inc) = parse_verbose_flag(&arg) {
                    *verbosity = verbosity.saturating_add(inc);
                    continue;
                }
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Mode::Help),
                    "--stdin" => from_stdin = true,
                    other if provider.is_none() => {
                        let parsed = other
                            .parse::<ProviderKeyId>()
                            .map_err(|err| err.to_string())?;
                        provider = Some(parsed);
                    }
                    other => {
                        return Err(format!(
                            "unexpected argument `{other}` to `keys set` (never pass plaintext keys in CLI args; use `--stdin` or enter at the prompt)"
                        ));
                    }
                }
            }
            let Some(provider) = provider else {
                return Err(
                    "keys set requires a provider (openai|anthropic|gemini|openrouter|xai|groq|deepgram|elevenlabs)"
                        .to_owned(),
                );
            };
            Ok(Mode::Keys {
                action: KeysAction::Set {
                    provider,
                    from_stdin,
                },
            })
        }
        "remove" => {
            let mut provider: Option<ProviderKeyId> = None;
            for arg in iter {
                if let Some(inc) = parse_verbose_flag(&arg) {
                    *verbosity = verbosity.saturating_add(inc);
                    continue;
                }
                match arg.as_str() {
                    "-h" | "--help" => return Ok(Mode::Help),
                    other if provider.is_none() => {
                        let parsed = other
                            .parse::<ProviderKeyId>()
                            .map_err(|err| err.to_string())?;
                        provider = Some(parsed);
                    }
                    other => {
                        return Err(format!("unexpected argument `{other}` to `keys remove`"));
                    }
                }
            }
            let Some(provider) = provider else {
                return Err(
                    "keys remove requires a provider (openai|anthropic|gemini|openrouter|xai|groq|deepgram|elevenlabs)"
                        .to_owned(),
                );
            };
            Ok(Mode::Keys {
                action: KeysAction::Remove { provider },
            })
        }
        other => Err(format!(
            "unknown keys command `{other}` (expected status|set|remove)"
        )),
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
                    format!("unknown ctl backend `{raw}` (expected local|cascaded|xai-s2s)")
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
                  [--backend local|cascaded|xai-s2s] [--xai-voice eve|ara|leo|rex|sal]
                  [--llm-url <url>] [--llm-model <name>] [--llama-bin <path>]
                  [--gguf <path>] [--gpu-backend auto|vulkan|metal|cpu]
                  [--ctx-size <n>] [--llama-device <name>] [--keep-llm-warm]
                  [--barge-in|--no-barge-in] [--barge-in-ms <50..5000>] [--barge-in-rms <0.0..1.0>]
                  [--barge-in-threshold <0.0..1.0>] [--aec-delay-ms <0..600>]
                  [--wake-phrase <phrase>]... [--sleep-phrase <phrase>]...
                  [--hibernate-phrase <phrase>]...
                  [--mock-audio] [--mock-voice] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] login xai
  softwaked [-v|-vv|--verbose] logout xai
  softwaked [-v|-vv|--verbose] auth status
  softwaked [-v|-vv|--verbose] keys <status|set <provider> [--stdin]|remove <provider>>
  softwaked [-v|-vv|--verbose] setup [--dry-run] [--with-llm] [--stt tiny|base|parakeet]
                  [--soul-dir <dir>] [--data-dir <dir>] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] doctor [--soul-dir <dir>] [--data-dir <dir>]
                  [--llm-url <url>] [-v|-vv|--verbose]
  softwaked [-v|-vv|--verbose] ctl [--socket <path>] [-v|-vv|--verbose]
                <status|setup-status|wake|sleep|hibernate|resume|mute|unmute|reload-soul|backend <local|cascaded|xai-s2s> [--voice <name>]|say \"...\">
"
    );
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicU64, Ordering};

    use softwake_ipc::VoiceBackend;
    use softwake_voice::{GpuBackend, ProviderKeyId};

    use super::{
        CtlAction, KeysAction, Mode, ParsedCli, default_log_directive, parse_args,
        resolve_serve_settings, run_keys_with_io,
    };
    use crate::config::{
        PersistedBargeInConfig, PersistedCascadedConfig, PersistedPhrasesConfig,
        PersistedToolsConfig, UserConfig, save_to,
    };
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
                    barge_in_enabled: None,
                    barge_in_ms: None,
                    barge_in_rms: None,
                    barge_in_threshold: None,
                    aec_delay_ms: None,
                    wake_phrases: vec![],
                    sleep_phrases: vec![],
                    hibernate_phrases: vec![],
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
                    barge_in_enabled: None,
                    barge_in_ms: None,
                    barge_in_rms: None,
                    barge_in_threshold: None,
                    aec_delay_ms: None,
                    wake_phrases: vec![],
                    sleep_phrases: vec![],
                    hibernate_phrases: vec![],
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
                    barge_in_enabled: Some(false),
                    barge_in_ms: Some(450),
                    barge_in_rms: Some(0.05),
                    barge_in_threshold: Some(0.8),
                    aec_delay_ms: Some(60),
                    wake_phrases: vec![],
                    sleep_phrases: vec![],
                    hibernate_phrases: vec![],
                },
            }
        );

        // `--barge-in` explicitly overrides `--no-barge-in` / persisted disabled setting.
        let re_enabled = parse_args(args(&["serve", "--no-barge-in", "--barge-in"]))
            .expect("--barge-in override");
        assert!(matches!(
            re_enabled.mode,
            Mode::Serve {
                barge_in_enabled: Some(true),
                ..
            }
        ));

        // Repeatable phrase flags accumulate in order.
        let phrases = parse_args(args(&[
            "serve",
            "--wake-phrase",
            "hey nova",
            "--wake-phrase",
            "softwake",
            "--sleep-phrase",
            "nova sleep",
            "--hibernate-phrase",
            "nova hibernate",
        ]))
        .expect("phrase flags");
        assert!(matches!(
            phrases.mode,
            Mode::Serve {
                ref wake_phrases,
                ref sleep_phrases,
                ref hibernate_phrases,
                ..
            } if wake_phrases == &["hey nova", "softwake"]
                && sleep_phrases == &["nova sleep"]
                && hibernate_phrases == &["nova hibernate"]
        ));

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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn serve_settings_precedence_layers_defaults_config_json_and_cli_overrides() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-cli-cfg-{}-{id}", std::process::id()));
        let cfg_path = dir.join("config.json");

        // 1. Missing config.json -> tuned defaults.
        let defaults = resolve_serve_settings(
            Some(&cfg_path),
            None,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            &[],
        )
        .expect("defaults");
        let default_bi = defaults.barge_in;
        let default_ph = defaults.phrases;
        assert_eq!(defaults.backend, VoiceBackend::Local);
        assert_eq!(defaults.cascaded, PersistedCascadedConfig::default());
        assert!(default_bi.enabled);
        assert_eq!(default_bi.hold_ms, 200);
        assert!((default_bi.min_rms - 0.015).abs() < 1e-6);
        assert!((default_bi.vad_threshold - 0.65).abs() < 1e-6);
        assert_eq!(default_bi.aec_delay_ms, None);
        assert_eq!(
            default_ph
                .wake
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["hey softwake"]
        );

        // 2. Persisted config.json overrides defaults.
        let persisted = UserConfig {
            version: 1,
            backend: Some(VoiceBackend::Cascaded),
            barge_in: PersistedBargeInConfig {
                enabled: false,
                hold_ms: 350,
                min_rms: 0.025,
                vad_threshold: 0.72,
                aec_delay_ms: Some(45),
            },
            phrases: PersistedPhrasesConfig {
                wake: vec!["hey nova".to_owned()],
                sleep: vec!["nova sleep".to_owned()],
                hibernate: vec!["nova hibernate".to_owned()],
            },
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig {
                llm_provider: "gemini".to_owned(),
                ..PersistedCascadedConfig::default()
            },
        };
        save_to(&cfg_path, &persisted).expect("save config.json");

        let from_disk = resolve_serve_settings(
            Some(&cfg_path),
            None,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            &[],
        )
        .expect("from disk");
        let from_disk_bi = from_disk.barge_in;
        let from_disk_ph = from_disk.phrases;
        assert_eq!(from_disk.backend, VoiceBackend::Cascaded);
        assert_eq!(from_disk.cascaded.llm_provider, "gemini");
        assert!(!from_disk_bi.enabled);
        assert_eq!(from_disk_bi.hold_ms, 350);
        assert!((from_disk_bi.min_rms - 0.025).abs() < 1e-6);
        assert!((from_disk_bi.vad_threshold - 0.72).abs() < 1e-6);
        assert_eq!(from_disk_bi.aec_delay_ms, Some(45));
        assert_eq!(
            from_disk_ph
                .wake
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["hey nova"]
        );
        assert_eq!(
            from_disk_ph
                .sleep
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["nova sleep"]
        );

        // 3. Explicit CLI overrides win over config.json while preserving un-overridden fields.
        let cli = resolve_serve_settings(
            Some(&cfg_path),
            Some(VoiceBackend::Local),
            Some(true),
            Some(180),
            None,
            Some(0.60),
            None,
            &["hey jarvis".to_owned(), "softwake".to_owned()],
            &[],
            &[],
        )
        .expect("cli overrides");
        let cli_bi = cli.barge_in;
        let cli_ph = cli.phrases;
        assert_eq!(cli.backend, VoiceBackend::Local);
        assert!(cli_bi.enabled);
        assert_eq!(cli_bi.hold_ms, 180);
        assert!((cli_bi.min_rms - 0.025).abs() < 1e-6);
        assert!((cli_bi.vad_threshold - 0.60).abs() < 1e-6);
        assert_eq!(cli_bi.aec_delay_ms, Some(45));
        assert_eq!(
            cli_ph.wake.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["hey jarvis", "softwake"]
        );
        assert_eq!(
            cli_ph.sleep.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["nova sleep"]
        );
        assert_eq!(
            cli_ph
                .hibernate
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["nova hibernate"]
        );

        // 4. Invalid CLI phrase fails strictly and names the offending phrase.
        let err = resolve_serve_settings(
            Some(&cfg_path),
            None,
            None,
            None,
            None,
            None,
            None,
            &["hi".to_owned()],
            &[],
            &[],
        )
        .err()
        .expect("invalid CLI phrase");
        assert!(err.contains("hi"), "{err}");

        // 5. Invalid persisted phrases in config.json warn and fall back to defaults instead of crashing.
        let bad_disk = UserConfig {
            version: 1,
            backend: None,
            barge_in: PersistedBargeInConfig::default(),
            phrases: PersistedPhrasesConfig {
                wake: vec!["hi".to_owned()],
                sleep: vec!["go to sleep".to_owned()],
                hibernate: vec![],
            },
            tools: PersistedToolsConfig::default(),
            cascaded: PersistedCascadedConfig::default(),
        };
        save_to(&cfg_path, &bad_disk).expect("save bad config.json");
        let fallback = resolve_serve_settings(
            Some(&cfg_path),
            None,
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            &[],
        )
        .expect("fallback on invalid saved phrases");
        let fallback_ph = fallback.phrases;
        assert_eq!(
            fallback_ph
                .wake
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["hey softwake"]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn parses_cascaded_backend_and_keys_cli_commands_and_never_prints_secrets() {
        static NEXT: AtomicU64 = AtomicU64::new(1);

        // `--backend cascaded` and `ctl backend cascaded`
        let serve_cascaded =
            parse_args(args(&["serve", "--backend", "cascaded"])).expect("serve cascaded");
        assert!(matches!(
            serve_cascaded.mode,
            Mode::Serve {
                backend: Some(VoiceBackend::Cascaded),
                ..
            }
        ));
        let ctl_cascaded =
            parse_args(args(&["ctl", "backend", "cascaded"])).expect("ctl backend cascaded");
        assert_eq!(
            ctl_cascaded.mode,
            Mode::Ctl {
                socket: None,
                action: CtlAction::Backend {
                    backend: VoiceBackend::Cascaded,
                    voice: None,
                },
            }
        );

        // `keys status`, `keys set <provider> --stdin`, `keys remove <provider>`
        assert_eq!(
            parse_args(args(&["keys", "status"]))
                .expect("keys status")
                .mode,
            Mode::Keys {
                action: KeysAction::Status,
            }
        );
        assert_eq!(
            parse_args(args(&["keys", "set", "deepgram", "--stdin"]))
                .expect("keys set")
                .mode,
            Mode::Keys {
                action: KeysAction::Set {
                    provider: ProviderKeyId::Deepgram,
                    from_stdin: true,
                },
            }
        );
        assert_eq!(
            parse_args(args(&["keys", "remove", "deepgram"]))
                .expect("keys remove")
                .mode,
            Mode::Keys {
                action: KeysAction::Remove {
                    provider: ProviderKeyId::Deepgram,
                },
            }
        );
        // Plaintext secret in CLI argv must be rejected!
        assert!(parse_args(args(&["keys", "set", "openai", "sk-secret-in-argv"])).is_err());
        assert!(parse_args(args(&["keys", "set", "unknown-provider"])).is_err());
        assert!(parse_args(args(&["keys"])).is_err());

        // End-to-end `keys set --stdin` -> `keys status` -> `keys remove` with zero secrets printed.
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-cli-keys-{}-{id}", std::process::id()));
        let keys_path = root.join("provider-keys.json");
        let xai_path = root.join("xai-auth.json");
        let secret = "dg-ultra-secret-token-778899";

        let env_lookup = |var: &str| {
            if var == "OPENAI_API_KEY" {
                Some("sk-env-secret-value-112233".to_owned())
            } else {
                None
            }
        };

        // Set Deepgram key via --stdin
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut input = Cursor::new(format!("{secret}\n"));
        let code = run_keys_with_io(
            &KeysAction::Set {
                provider: ProviderKeyId::Deepgram,
                from_stdin: true,
            },
            &keys_path,
            &xai_path,
            env_lookup,
            &mut input,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let out_str = String::from_utf8(out).expect("utf8");
        let err_str = String::from_utf8(err).expect("utf8");
        assert!(out_str.contains("deepgram"), "{out_str}");
        assert!(out_str.contains("configured (file)"), "{out_str}");
        assert!(!out_str.contains(secret), "stdout leaked secret: {out_str}");
        assert!(!err_str.contains(secret), "stderr leaked secret: {err_str}");

        // Status lists all 8 providers (including groq) and zero secret bytes.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut empty_in = Cursor::new(Vec::<u8>::new());
        let code = run_keys_with_io(
            &KeysAction::Status,
            &keys_path,
            &xai_path,
            env_lookup,
            &mut empty_in,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let status_str = String::from_utf8(out).expect("utf8");
        assert!(
            status_str.contains("deepgram   : configured (file)"),
            "{status_str}"
        );
        assert!(
            status_str.contains("openai     : configured (env)"),
            "{status_str}"
        );
        assert!(
            status_str.contains("groq       : not configured"),
            "{status_str}"
        );
        assert!(
            status_str.contains("anthropic  : not configured"),
            "{status_str}"
        );
        assert!(!status_str.contains(secret));
        assert!(!status_str.contains("sk-env-secret-value-112233"));

        // Remove Deepgram key -> reports not configured.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_keys_with_io(
            &KeysAction::Remove {
                provider: ProviderKeyId::Deepgram,
            },
            &keys_path,
            &xai_path,
            env_lookup,
            &mut empty_in,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let rm_str = String::from_utf8(out).expect("utf8");
        assert!(rm_str.contains("Removed saved API key for deepgram"));
        assert!(rm_str.contains("not configured"));
        assert!(!rm_str.contains(secret));

        // Remove OpenAI (not in file, env set) -> notes env still configured.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_keys_with_io(
            &KeysAction::Remove {
                provider: ProviderKeyId::OpenAi,
            },
            &keys_path,
            &xai_path,
            env_lookup,
            &mut empty_in,
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        let rm_openai = String::from_utf8(out).expect("utf8");
        assert!(rm_openai.contains("still configured (env: OPENAI_API_KEY)"));
        assert!(!rm_openai.contains("sk-env-secret-value-112233"));

        let _ = fs::remove_dir_all(&root);
    }
}
