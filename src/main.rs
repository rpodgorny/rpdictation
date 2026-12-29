use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use cpal::traits::StreamTrait;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::env;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

mod audio;
mod focus;
mod input_device;
mod providers;
use focus::FocusProvider;
use providers::{
    google::GoogleProvider, groq::GroqProvider, mistral::MistralProvider, openai::OpenAIProvider,
    TranscriptionProvider,
};

const SAMPLE_RATE: u32 = 16000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const BYTES_PER_SAMPLE: usize = (BITS_PER_SAMPLE / 8) as usize;
const MIN_RECORDING_DURATION_SECONDS: f64 = 1.0;
/// How long opening and starting the input stream may take before giving up.
const AUDIO_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

const FIFO_PATH: &str = "/tmp/rpdictation_stop";

async fn send_notification(message: &str, expire: bool) {
    let expire_time = if expire { "3000" } else { "0" };
    let _ = tokio::process::Command::new("notify-send")
        .args([
            "--hint=string:x-canonical-private-synchronous:rpdictation",
            &format!("--expire-time={}", expire_time),
        ])
        .arg(message)
        .status()
        .await;
}

struct ClipboardSnapshot {
    mime: String,
    data: Vec<u8>,
}

async fn save_selection(primary: bool) -> Option<ClipboardSnapshot> {
    let mut list_args: Vec<&str> = vec!["--list-types"];
    if primary {
        list_args.push("--primary");
    }
    let list_out = tokio::process::Command::new("wl-paste")
        .args(&list_args)
        .output()
        .await
        .ok()?;
    if !list_out.status.success() {
        return None;
    }
    let mime = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    if mime.is_empty() {
        return None;
    }

    let mut read_args: Vec<&str> = vec!["--no-newline", "--type", &mime];
    if primary {
        read_args.push("--primary");
    }
    let data_out = tokio::process::Command::new("wl-paste")
        .args(&read_args)
        .output()
        .await
        .ok()?;
    if !data_out.status.success() {
        return None;
    }

    Some(ClipboardSnapshot {
        mime,
        data: data_out.stdout,
    })
}

async fn restore_selection(primary: bool, snap: Option<ClipboardSnapshot>) -> Result<()> {
    match snap {
        Some(s) => {
            let mut cmd = tokio::process::Command::new("wl-copy");
            cmd.arg("--type").arg(&s.mime);
            if primary {
                cmd.arg("--primary");
            }
            cmd.stdin(std::process::Stdio::piped());
            let mut child = cmd.spawn().context("Failed to spawn wl-copy for restore")?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&s.data).await.ok();
            }
            child.wait().await.context("wl-copy restore failed")?;
        }
        None => {
            let mut cmd = tokio::process::Command::new("wl-copy");
            cmd.arg("--clear");
            if primary {
                cmd.arg("--primary");
            }
            cmd.status().await.context("wl-copy --clear failed")?;
        }
    }
    Ok(())
}

fn get_pid_path() -> PathBuf {
    let uid = nix::unistd::getuid();
    PathBuf::from(format!("/run/user/{}/rpdictation.pid", uid))
}

/// The PID file through which `stop` and `toggle` find the recording
/// instance. Removed again when dropped, so every way out of a recording
/// cleans it up; only a kill leaves it behind, and `is_instance_running`
/// ignores a PID file whose process is gone.
struct PidFile {
    path: PathBuf,
}

impl PidFile {
    fn create(path: PathBuf) -> Result<Self> {
        std::fs::write(&path, std::process::id().to_string())
            .with_context(|| format!("Failed to write PID file {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "Warning: Failed to remove PID file {}: {}",
                    self.path.display(),
                    e
                );
            }
        }
    }
}

async fn stop_recording() -> Result<()> {
    let pid_path = get_pid_path();

    // Check PID file exists
    let pid_str = tokio::fs::read_to_string(&pid_path)
        .await
        .context("No recording in progress (PID file not found)")?;
    let pid = pid_str.trim().parse::<i32>().context("Invalid PID file")?;

    // Check process exists and is rpdictation by reading /proc/<pid>/comm
    let comm_path = format!("/proc/{}/comm", pid);
    let comm = tokio::fs::read_to_string(&comm_path)
        .await
        .context("No recording in progress (process not running)")?;

    if comm.trim() != "rpdictation" {
        // PID was reused by another process, clean up stale file
        tokio::fs::remove_file(&pid_path).await?;
        anyhow::bail!(
            "No recording in progress (stale PID, was reused by '{}')",
            comm.trim()
        );
    }

    // Send signal
    kill(Pid::from_raw(pid), Signal::SIGUSR1).context("Failed to send stop signal")?;

    println!("Stop signal sent to recording process");
    Ok(())
}

async fn is_instance_running() -> Option<i32> {
    let pid_path = get_pid_path();
    let pid_str = tokio::fs::read_to_string(&pid_path).await.ok()?;
    let pid: i32 = pid_str.trim().parse().ok()?;

    let comm_path = format!("/proc/{}/comm", pid);
    let comm = tokio::fs::read_to_string(&comm_path).await.ok()?;

    if comm.trim() == "rpdictation" {
        Some(pid)
    } else {
        // Stale PID file, clean it up
        let _ = tokio::fs::remove_file(&pid_path).await;
        None
    }
}

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,

    /// Typing backend to use (e.g., wtype, ydotool)
    #[arg(long, value_name = "TOOL")]
    typer: Option<String>,

    /// Transcription provider(s): "openai", "mistral", "groq", or "google".
    /// Accepts a comma-separated list to retry in order on failure,
    /// e.g. "google,google,groq,mistral". Auto-detects a single provider
    /// based on API key availability if not specified.
    #[arg(long)]
    provider: Option<String>,

    /// OpenAI API key (overrides OPENAI_API_KEY environment variable)
    #[arg(long)]
    openai_api_key: Option<String>,

    /// Mistral API key (overrides MISTRAL_API_KEY environment variable)
    #[arg(long)]
    mistral_api_key: Option<String>,

    /// Groq API key (overrides GROQ_API_KEY environment variable)
    #[arg(long)]
    groq_api_key: Option<String>,

    /// Google API key (optional, uses default Chromium key if not provided)
    #[arg(long)]
    google_api_key: Option<String>,

    /// Language code for Google provider (e.g., en-us, cs-CZ) [default: en-us]
    #[arg(long)]
    language: Option<String>,

    /// Track window focus and restore it before typing
    #[arg(long)]
    track_window: bool,

    /// Press Enter after typing the transcription (requires --typer)
    #[arg(long)]
    enter: bool,

    /// Insert text via clipboard paste (wl-copy + Shift+Insert) instead of
    /// direct typing. Useful when the typer's direct-type path is broken
    /// (e.g. wtype on Niri) or strips diacritics (ydotool). Implicitly
    /// enabled for non-English languages.
    #[arg(long)]
    paste: bool,

    /// Input device(s) to record from, as a comma-separated list tried in
    /// order; the first one that exists and opens is used. Names are ALSA
    /// device names as listed by `arecord -L`, e.g. "pulse,default";
    /// "default" is the ALSA default device.
    #[arg(long, default_value = "pipewire,pulse,default")]
    input_device: String,
}

#[derive(Subcommand, Clone)]
enum Command {
    /// Start recording (default if no command specified)
    Start,
    /// Stop a running recording
    Stop,
    /// Toggle recording (start if not running, stop if running)
    Toggle,
}

/// Split a comma-separated chain option (`--provider`, `--input-device`) into
/// its trimmed, non-empty entries, in order. Fails if no entry is left.
fn parse_chain(list: &str, option: &str) -> Result<Vec<String>> {
    let chain: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if chain.is_empty() {
        anyhow::bail!("{} list is empty", option);
    }
    Ok(chain)
}

async fn main_async() -> Result<()> {
    let args = Args::parse();

    // Determine effective command (default to Start)
    let command = args.command.clone().unwrap_or(Command::Start);

    match command {
        Command::Stop => {
            return stop_recording().await;
        }
        Command::Toggle => {
            if is_instance_running().await.is_some() {
                return stop_recording().await;
            }
            // Fall through to start recording
        }
        Command::Start => {
            if let Some(pid) = is_instance_running().await {
                anyhow::bail!("Already running (pid {})", pid);
            }
            // Fall through to start recording
        }
    }

    // Write the PID file before anything slow (provider and window detection,
    // opening the input), so that `stop` and `toggle` reach this instance
    // while it is still starting up. Until the SIGUSR1 handler below is
    // installed, their signal simply terminates it.
    let pid_file = PidFile::create(get_pid_path())?;

    async fn command_exists(name: &str) -> bool {
        tokio::process::Command::new("which")
            .arg(name)
            .stdout(std::process::Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false)
    }

    if let Some(ref typer) = args.typer {
        if !command_exists(typer).await {
            eprintln!("{} command not found. Please install it.", typer);
            return Ok(());
        }
    }

    // Helper to get OpenAI API key from CLI arg or environment
    fn get_openai_api_key(args: &Args) -> Option<String> {
        // Check CLI argument first
        if let Some(ref key) = args.openai_api_key {
            if !key.is_empty() {
                return Some(key.clone());
            }
        }
        // Check environment variable
        if let Ok(key) = env::var("OPENAI_API_KEY") {
            if !key.is_empty() {
                return Some(key);
            }
        }
        None
    }

    // Helper to get Mistral API key from CLI arg or environment
    fn get_mistral_api_key(args: &Args) -> Option<String> {
        if let Some(ref key) = args.mistral_api_key {
            if !key.is_empty() {
                return Some(key.clone());
            }
        }
        if let Ok(key) = env::var("MISTRAL_API_KEY") {
            if !key.is_empty() {
                return Some(key);
            }
        }
        None
    }

    // Helper to get Groq API key from CLI arg or environment
    fn get_groq_api_key(args: &Args) -> Option<String> {
        if let Some(ref key) = args.groq_api_key {
            if !key.is_empty() {
                return Some(key.clone());
            }
        }
        if let Ok(key) = env::var("GROQ_API_KEY") {
            if !key.is_empty() {
                return Some(key);
            }
        }
        None
    }

    let language = args.language.as_deref().unwrap_or("en-us");

    let build_provider = |name: &str| -> Result<Box<dyn TranscriptionProvider>> {
        match name {
            "openai" => {
                let api_key = get_openai_api_key(&args).context(
                    "OPENAI_API_KEY environment variable not set or --openai-api-key not provided",
                )?;
                Ok(Box::new(OpenAIProvider::new(api_key)))
            }
            "mistral" => {
                let api_key = get_mistral_api_key(&args).context(
                    "MISTRAL_API_KEY environment variable not set or --mistral-api-key not provided",
                )?;
                Ok(Box::new(MistralProvider::new(api_key)))
            }
            "groq" => {
                let api_key = get_groq_api_key(&args).context(
                    "GROQ_API_KEY environment variable not set or --groq-api-key not provided",
                )?;
                Ok(Box::new(GroqProvider::new(api_key)))
            }
            "google" => Ok(Box::new(GoogleProvider::new(
                args.google_api_key.clone(),
                language.to_string(),
            ))),
            other => anyhow::bail!(
                "Invalid provider '{}'. Valid options: openai, mistral, groq, google",
                other
            ),
        }
    };

    // Build the provider chain. A comma-separated list means "try these in order,
    // falling back to the next on failure". Auto-detection yields a single provider.
    let providers: Vec<Box<dyn TranscriptionProvider>> = match args.provider.as_deref() {
        Some(list) => {
            let mut providers: Vec<Box<dyn TranscriptionProvider>> = Vec::new();
            for name in parse_chain(list, "--provider")? {
                providers.push(build_provider(&name)?);
            }
            let names: Vec<&str> = providers.iter().map(|p| p.name()).collect();
            eprintln!("Provider chain: {}", names.join(" -> "));
            providers
        }
        None => {
            // Auto-detect: build a best-effort fallback chain from every provider
            // that has an API key available, ordered cheapest-first. Google is
            // always appended last since it has a built-in default key.
            let mut providers: Vec<Box<dyn TranscriptionProvider>> = Vec::new();
            if let Some(api_key) = get_groq_api_key(&args) {
                providers.push(Box::new(GroqProvider::new(api_key)));
            }
            if let Some(api_key) = get_openai_api_key(&args) {
                providers.push(Box::new(OpenAIProvider::new(api_key)));
            }
            if let Some(api_key) = get_mistral_api_key(&args) {
                providers.push(Box::new(MistralProvider::new(api_key)));
            }
            providers.push(Box::new(GoogleProvider::new(
                args.google_api_key.clone(),
                language.to_string(),
            )));
            let names: Vec<&str> = providers.iter().map(|p| p.name()).collect();
            eprintln!("Auto-detected provider chain: {}", names.join(" -> "));
            providers
        }
    };

    let device_chain = parse_chain(&args.input_device, "--input-device")?;
    eprintln!("Input device chain: {}", device_chain.join(" -> "));

    // Initialize focus provider if tracking is enabled
    let focus_provider: Option<Box<dyn FocusProvider>> = if args.track_window {
        match focus::detect_focus_provider().await {
            Some(fp) => {
                eprintln!("Using focus provider: {}", fp.name());
                Some(fp)
            }
            None => {
                eprintln!("Warning: --track-window enabled but no compositor detected, focus tracking disabled");
                None
            }
        }
    } else {
        None
    };

    // Capture focused window at recording start
    let saved_window_id = if let Some(ref fp) = focus_provider {
        match fp.get_focused_window().await {
            Ok(wid) => {
                if let Some(ref w) = wid {
                    eprintln!("Captured window ID: {:?}", w);
                }
                wid
            }
            Err(e) => {
                eprintln!("Warning: Failed to capture focused window: {}", e);
                None
            }
        }
    } else {
        None
    };

    // Collect raw samples in memory
    let samples: Arc<Mutex<Vec<i16>>> = Arc::new(Mutex::new(Vec::new()));

    // Configure input stream
    let config = cpal::StreamConfig {
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };

    let samples_clone = Arc::clone(&samples);
    let opened = input_device::open_within(AUDIO_OPEN_TIMEOUT, move || {
        let (device_name, stream) =
            input_device::open_input_stream(&device_chain, config, move |data: &[f32], _: &_| {
                if let Ok(mut guard) = samples_clone.try_lock() {
                    guard.extend(data.iter().map(|&s| (s * i16::MAX as f32) as i16));
                }
            })?;
        stream.play()?;
        Ok((device_name, stream))
    })
    .map_err(|e| {
        if e.is::<input_device::TimedOut>() {
            e.context("Audio input not ready (is wireplumber running?)")
        } else {
            e
        }
    });
    let (device_name, stream) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            send_notification(&format!("Error: {:#}", e), true).await;
            return Err(e);
        }
    };
    eprintln!("Recording from input device: {}", device_name);

    if tokio::fs::metadata(FIFO_PATH).await.is_ok() {
        tokio::fs::remove_file(FIFO_PATH).await?;
    }
    nix::unistd::mkfifo(FIFO_PATH, nix::sys::stat::Mode::S_IRWXU)?;

    let stdin_is_tty = std::io::stdin().is_terminal();

    println!("Recording... Stop with:");
    println!("- Run: rpdictation stop, or");
    if stdin_is_tty {
        println!("- Press Enter, or");
    }
    println!("- Run: echo x > {}, or", FIFO_PATH);
    println!("- Click the notification");
    println!();

    let cancel_token = CancellationToken::new();

    let start_time = tokio::time::Instant::now();

    let timer_handle = tokio::spawn({
        let cancel_token = cancel_token.clone();
        async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => { break; }
                    _ = interval.tick() => {
                        let elapsed = start_time.elapsed();
                        let minutes = elapsed.as_secs() / 60;
                        let seconds = elapsed.as_secs() % 60;

                        // Update notification (fire-and-forget, uses same hint to replace)
                        let _ = tokio::process::Command::new("notify-send")
                            .args([
                                "--hint=string:x-canonical-private-synchronous:rpdictation",
                                "--expire-time=0",
                            ])
                            .arg(format!("Recording {:02}:{:02}", minutes, seconds))
                            .spawn();

                        // Keep terminal output
                        print!("\rRecording length: {:02}:{:02}", minutes, seconds);
                        let _ = tokio::io::stdout().flush().await;
                    }
                }
            }
            eprintln!("timer exit");
            Ok::<_, anyhow::Error>(())
        }
    });

    let (stdin_tx, mut stdin_rx) = tokio::sync::oneshot::channel::<()>();
    let stdin_handle = tokio::spawn({
        let cancel_token = cancel_token.clone();
        async move {
            if !stdin_is_tty {
                // Not a TTY, just wait for cancellation
                cancel_token.cancelled().await;
                eprintln!("stdin exit (not a tty)");
                return Ok::<_, anyhow::Error>(());
            }

            let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
            let mut buf = String::new();
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                _ = stdin.read_line(&mut buf) => {
                    stdin_tx.send(()).map_err(|_| anyhow::anyhow!("Failed to send stdin signal"))?;
                }
            }
            eprintln!("stdin exit");
            Ok::<_, anyhow::Error>(())
        }
    });

    let (fifo_tx, mut fifo_rx) = tokio::sync::oneshot::channel();
    let fifo_handle = tokio::spawn({
        let cancel_token = cancel_token.clone();
        async move {
            eprintln!("fifo open");
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                _ = tokio::fs::File::open(FIFO_PATH) => {
                    fifo_tx.send(()).map_err(|_| anyhow::anyhow!("Failed to send fifo signal"))?;
                }
            }
            /*
            let mut fifo = File::open(FIFO_PATH).await?;
            let mut buf = [0u8; 1];
            eprintln!("fifo select");
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                /*_ = fifo.read(&mut buf) => {
                    fifo_tx.send(()).map_err(|_| anyhow::anyhow!("Failed to send fifo signal"))?;
                }*/
            }
            */
            eprintln!("fifo exit");
            Ok::<_, anyhow::Error>(())
        }
    });

    let (notify_tx, mut notify_rx) = tokio::sync::oneshot::channel();
    let notify_handle = tokio::spawn({
        let mut proc_notify = tokio::process::Command::new("notify-send")
            .args([
                "--hint=string:x-canonical-private-synchronous:rpdictation",
                "--expire-time=0",
                "--wait",
                "--action=stop=Stop",
            ])
            .arg("Recording 00:00")
            .spawn()
            .context("Failed to spawn notify-send")?;

        let cancel_token = cancel_token.clone();
        async move {
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                _ = proc_notify.wait() => {
                    notify_tx.send(()).map_err(|_| anyhow::anyhow!("Failed to send notify signal"))?;
                }
            }
            if let Some(pid) = proc_notify.id() {
                let pid = nix::unistd::Pid::from_raw(pid as i32);
                nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT)?;
                proc_notify.wait().await?; // TODO: i have to keep this here - why?
            }
            //eprintln!("notify extra kill");
            //proc_notify.kill().await?;
            //proc_notify.wait().await?;
            eprintln!("notify exit");
            Ok::<_, anyhow::Error>(())
        }
    });

    let (signal_tx, mut signal_rx) = tokio::sync::oneshot::channel();
    let signal_handle = tokio::spawn({
        let cancel_token = cancel_token.clone();
        async move {
            let mut sig =
                signal(SignalKind::user_defined1()).context("Failed to create signal handler")?;
            tokio::select! {
                _ = cancel_token.cancelled() => {}
                _ = sig.recv() => {
                    signal_tx.send(()).ok();
                }
            }
            eprintln!("signal exit");
            Ok::<_, anyhow::Error>(())
        }
    });

    let source = tokio::select! {
        _ = &mut stdin_rx => "stdin",
        _ = &mut fifo_rx => "fifo",
        _ = &mut notify_rx => "notify",
        _ = &mut signal_rx => "signal",
    };
    eprintln!("Stopped by {}", source);

    cancel_token.cancel();

    /*
        stdin_rx.close();
        fifo_rx.close();
        notify_rx.close();
    */

    eprintln!("joining");
    //timer_handle.await??;
    //stdin_handle.await??;
    //fifo_handle.await??;
    //notify_handle.await??;
    let _ = tokio::try_join!(
        timer_handle,
        stdin_handle,
        fifo_handle,
        notify_handle,
        signal_handle
    )
    .map_err(|_| anyhow::anyhow!("Failed to join"))?;
    eprintln!("joined");

    tokio::fs::remove_file(FIFO_PATH).await?;
    // Recording is over: let a new one start while this one is transcribed.
    drop(pid_file);

    drop(stream);
    send_notification("Analyzing audio...", false).await;

    let samples = Arc::try_unwrap(samples)
        .expect("samples Arc should have single owner after stream drop")
        .into_inner()
        .unwrap();

    let duration_seconds = samples.len() as f64 / SAMPLE_RATE as f64;
    let audio_duration = duration_seconds;
    let size_mb = (samples.len() * BYTES_PER_SAMPLE) as f64 / (1024.0 * 1024.0);
    println!(
        "Recording length: {:.1} seconds ({:.1} MB)",
        duration_seconds, size_mb
    );

    if duration_seconds < MIN_RECORDING_DURATION_SECONDS {
        eprintln!(
            "Recording too short ({:.1} seconds), discarding.",
            duration_seconds
        );
        send_notification("Recording too short, discarding", true).await;
        return Ok(());
    }

    let result: Result<(String, f64, usize)> = async {
        let wav_bytes =
            tokio::task::spawn_blocking(move || audio::samples_to_wav(&samples, SAMPLE_RATE))
                .await
                .context("WAV encoding task panicked")??;

        let total = providers.len();
        let mut text: Option<String> = None;
        let mut succeeded_idx: Option<usize> = None;
        let mut last_err: Option<anyhow::Error> = None;
        for (i, p) in providers.iter().enumerate() {
            let msg = if total == 1 {
                format!("Transcribing ({})...", p.name())
            } else if i == 0 {
                format!("Transcribing ({}) [1/{}]...", p.name(), total)
            } else {
                format!("Retrying with {} [{}/{}]...", p.name(), i + 1, total)
            };
            send_notification(&msg, false).await;
            println!("\n{}", msg);

            match p.transcribe(&wav_bytes, SAMPLE_RATE).await {
                Ok(t) => {
                    text = Some(t.trim().to_string());
                    succeeded_idx = Some(i);
                    break;
                }
                Err(e) => {
                    eprintln!("Provider {} failed: {:#}", p.name(), e);
                    last_err = Some(e);
                }
            }
        }
        let text = text.ok_or_else(|| {
            last_err
                .map(|e| e.context("all providers failed"))
                .unwrap_or_else(|| anyhow::anyhow!("all providers failed"))
        })?;
        let succeeded_idx = succeeded_idx.expect("succeeded_idx set on success");

        println!();
        println!("Transcription:");
        println!("{}", text);

        if let Some(ref typer) = args.typer {
            send_notification("Typing text...", false).await;
            println!("\nTyping text using {}...", typer);

            // Handle focus tracking if enabled
            let restore_window_id = if let (Some(ref fp), Some(ref saved_wid)) =
                (&focus_provider, &saved_window_id)
            {
                // Get current focused window
                let current_wid = fp.get_focused_window().await.ok().flatten();

                if current_wid.as_ref() != Some(saved_wid) {
                    // Focus changed, need to switch back
                    eprintln!(
                        "Focus changed from {:?} to {:?}, switching back",
                        saved_wid, current_wid
                    );

                    // Try to focus the original window
                    match fp.set_focused_window(saved_wid).await {
                        Ok(true) => {
                            eprintln!("Switched focus to original window");
                            // Remember current window for restoration after typing
                            current_wid
                        }
                        Ok(false) => {
                            eprintln!(
                                "Warning: Failed to switch to original window (may be closed), typing into current"
                            );
                            None
                        }
                        Err(e) => {
                            eprintln!("Warning: Error switching focus: {}, typing into current", e);
                            None
                        }
                    }
                } else {
                    // Focus unchanged, no need to restore
                    None
                }
            } else {
                None
            };

            // Non-English forces paste mode because ydotool's direct-type
            // strips diacritics at the evdev level.
            // See: https://github.com/ReimuNotMoe/ydotool/issues/249
            let paste = args.paste || !language.starts_with("en");

            // Type the text (and optionally press Enter)
            match typer.as_str() {
                "wtype" => {
                    if paste {
                        let saved_clipboard = save_selection(false).await;
                        let saved_primary = save_selection(true).await;

                        tokio::process::Command::new("wl-copy")
                            .args(["--", &text])
                            .status()
                            .await
                            .context("Failed to run wl-copy")?;
                        tokio::process::Command::new("wl-copy")
                            .args(["--primary", "--", &text])
                            .status()
                            .await
                            .context("Failed to run wl-copy --primary")?;

                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                        tokio::process::Command::new("wtype")
                            .args(["-M", "shift", "-k", "Insert", "-m", "shift"])
                            .status()
                            .await
                            .context("Failed to run wtype for Shift+Insert paste")?;

                        if args.enter {
                            tokio::process::Command::new("wtype")
                                .args(["-k", "Return"])
                                .status()
                                .await
                                .context("Failed to run wtype for Enter")?;
                        }

                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

                        restore_selection(false, saved_clipboard).await.ok();
                        restore_selection(true, saved_primary).await.ok();
                    } else {
                        let mut cmd = tokio::process::Command::new("wtype");
                        cmd.arg(&text);
                        if args.enter {
                            cmd.arg("-k").arg("Return");
                        }
                        cmd.status().await.context("Failed to run wtype")?;
                    }
                }
                "ydotool" => {
                    // Shift+Insert is more universal than Ctrl+V (doesn't work
                    // in all terminals/apps).
                    if paste {
                        let saved_clipboard = save_selection(false).await;
                        let saved_primary = save_selection(true).await;

                        // Set both CLIPBOARD and PRIMARY selections — Shift+Insert
                        // pastes from PRIMARY in many apps (especially terminals),
                        // while others paste from CLIPBOARD.
                        tokio::process::Command::new("wl-copy")
                            .args(["--", &text])
                            .status()
                            .await
                            .context("Failed to run wl-copy")?;
                        tokio::process::Command::new("wl-copy")
                            .args(["--primary", "--", &text])
                            .status()
                            .await
                            .context("Failed to run wl-copy --primary")?;

                        // Small delay to ensure clipboard is ready
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

                        // Shift+Insert to paste (42=KEY_LEFTSHIFT, 110=KEY_INSERT)
                        tokio::process::Command::new("ydotool")
                            .args(["key", "42:1", "110:1", "110:0", "42:0"])
                            .status()
                            .await
                            .context("Failed to run ydotool key for Shift+Insert paste")?;

                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

                        restore_selection(false, saved_clipboard).await.ok();
                        restore_selection(true, saved_primary).await.ok();
                    } else {
                        tokio::process::Command::new("ydotool")
                            .args(["type", "-d", "1", "--", &text])
                            .status()
                            .await
                            .context("Failed to run ydotool")?;
                    }
                    if args.enter {
                        tokio::process::Command::new("ydotool")
                            .args(["key", "28:1", "28:0"])
                            .status()
                            .await
                            .context("Failed to run ydotool key")?;
                    }
                }
                _ => {
                    eprintln!("Unknown typer '{}'. Supported: wtype, ydotool", typer);
                    return Ok((text, audio_duration, succeeded_idx));
                }
            }

            // Restore focus to the window that was focused before we switched
            if let (Some(ref fp), Some(ref restore_wid)) = (&focus_provider, &restore_window_id) {
                eprintln!("Restoring focus to {:?}", restore_wid);
                if let Err(e) = fp.set_focused_window(restore_wid).await {
                    eprintln!("Warning: Failed to restore focus: {}", e);
                }
            }
        }

        Ok((text, audio_duration, succeeded_idx))
    }
    .await;

    match result {
        Ok((text, audio_duration, succeeded_idx)) => {
            // Show first ~50 chars of transcription in notification.
            // Must use .chars().count() instead of .len() because non-English
            // text (e.g. Czech ě, ř, ž) uses multi-byte UTF-8 characters —
            // slicing by byte index would panic at a non-char boundary.
            let preview = if text.chars().count() > 50 {
                format!("{}...", text.chars().take(50).collect::<String>())
            } else {
                text.clone()
            };
            send_notification(&format!("Done: {}", preview), true).await;

            println!();
            println!("Audio duration: {:.1} seconds", duration_seconds);
            if let Some(cost_per_min) = providers[succeeded_idx].cost_per_minute() {
                let minutes = (audio_duration / 60.0).ceil();
                let cost = minutes * cost_per_min;
                println!("Cost: ${:.4}", cost);
            }
        }
        Err(e) => {
            send_notification(&format!("Error: {:#}", e), true).await;
            return Err(e);
        }
    }

    eprintln!("exit");
    Ok(())
}

fn main() {
    // Load .env file before starting async runtime (blocking but only at startup)
    if std::path::Path::new(".env").exists() {
        println!("loading environment from .env");
        if let Err(e) = dotenvy::dotenv() {
            eprintln!("Warning: Failed to load .env file: {}", e);
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let result = rt.block_on(main_async());

    eprintln!("rt shutdown");
    rt.shutdown_background(); // TODO: fucking hack - this is not graceful shutdown
                              //rt.shutdown_timeout(std::time::Duration::from_secs(10));
    eprintln!("main exit");

    if let Err(e) = result {
        eprintln!("Error: {:#}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_chain_splits_on_commas_and_trims() {
        assert_eq!(
            parse_chain(" pulse ,, default ", "--input-device").unwrap(),
            ["pulse", "default"]
        );
    }

    fn test_pid_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rpdictation-test-{}-{}.pid",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn pid_file_create_writes_own_pid() {
        let path = test_pid_path("writes");
        let _pid_file = PidFile::create(path.clone()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn pid_file_drop_removes_file() {
        let path = test_pid_path("drop");
        drop(PidFile::create(path.clone()).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn pid_file_drop_tolerates_file_already_removed() {
        let path = test_pid_path("gone");
        let pid_file = PidFile::create(path.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();
        drop(pid_file);
        assert!(!path.exists());
    }

    #[test]
    fn parse_chain_rejects_empty_list_naming_the_option() {
        let err = parse_chain(" , ", "--provider").unwrap_err();
        assert_eq!(err.to_string(), "--provider list is empty");
    }
}
