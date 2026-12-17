mod audio;
mod capture;
mod core;
mod executor;
mod overlay;
mod safety;
mod transport;
mod uia;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

use crate::audio::{load_wav_mono_16khz, MicCaptureGuard, SileroVadProcessor, VadConfig, VadEvent, VAD_CHUNK_SAMPLES, VAD_FRAME_SAMPLES};
use crate::capture::{AcquireOutcome, DxgiCapturer, FrameEncoder};
use crate::core::{
    normalized_to_physical, resolve_creds_api_key, resolve_creds_path, Action, Config,
    ExecutionOutcome, FrameBenchStats, ImageFormat, MouseButton, RectPx, UiElement,
};
use crate::executor::{
    build_feedback_from_observation, init_per_monitor_dpi_v2, is_foreground_window_uipi_blocked,
    maybe_refine_click_crop_zoom, settle_post_action, Win32Executor,
};
use crate::overlay::{HudCommand, HudHandle, HudOverlayGuard, HudPhase};
use crate::safety::{run_cancelable_risk_countdown, KillSwitchGuard};
use crate::transport::{
    GeminiLiveConfig, HarnessCommand, ModelTransport, ToolFeedback, TransportEvent,
    WarmHandoverTransport,
};
use crate::uia::{
    resolve_click_target, CropZoomRefiner, GeminiFlashLiteRefiner, SnapResolution, UiaWorkerGuard,
};

#[derive(Parser, Debug)]
#[command(
    name = "glide-rs",
    version,
    about = "Glide — action-first Windows computer-use harness (runs live harness by default)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum FormatArg {
    Jpeg,
    Png,
}

impl From<FormatArg> for ImageFormat {
    fn from(v: FormatArg) -> Self {
        match v {
            FormatArg::Jpeg => ImageFormat::Jpeg,
            FormatArg::Png => ImageFormat::Png,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Verify Phase 0/1 environment: DPI v2, DXGI output, cpal WASAPI, Silero VAD ONNX, and kill-switch hooks.
    Doctor {
        #[arg(long, default_value = "assets/silero_vad.onnx")]
        vad_model: PathBuf,
        #[arg(long, default_value_t = 0)]
        monitor: u32,
    },
    /// Benchmark DXGI capture + 1280x720 downscale + PNG/JPEG encoding latency.
    Bench {
        #[arg(long, default_value_t = 30)]
        frames: usize,
        #[arg(long, value_enum, default_value_t = FormatArg::Png)]
        format: FormatArg,
        #[arg(long, default_value_t = 0)]
        monitor: u32,
        #[arg(long, default_value_t = 82)]
        quality: u8,
        /// Optional output path to save the last encoded frame for visual inspection.
        #[arg(long)]
        save_sample: Option<PathBuf>,
    },
    /// Inspect live foreground UIA control tree and test guarded semantic magnetic snap.
    Uia {
        /// Normalized [0..1000] X coordinate on the target monitor.
        #[arg(long)]
        x: Option<f32>,
        /// Normalized [0..1000] Y coordinate on the target monitor.
        #[arg(long)]
        y: Option<f32>,
        /// Target control label to test semantic magnetic snap.
        #[arg(long)]
        label: Option<String>,
        /// Optional target control type (e.g., Button, Edit, MenuItem).
        #[arg(long)]
        control_type: Option<String>,
        /// Maximum number of UIA elements to include in output.
        #[arg(long, default_value_t = 15)]
        limit: usize,
    },
    /// Live safety-hook smoke test: arms WH_MOUSE_LL / WH_KEYBOARD_LL and reports physical takeover latency.
    WatchKillSwitch {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        #[arg(long, default_value_t = 30)]
        mouse_px: i32,
    },
    /// Execute a single local Win32 test action (click/type/chord) through the Phase 1 executor.
    Act {
        /// Explicitly confirm destructive/high-impact actions past the local risk gate.
        #[arg(long)]
        confirm_risk: bool,
        #[command(subcommand)]
        action: ActCommand,
    },
    /// Start the live Gemini Live + Silero VAD + DXGI + UIA + Win32Executor closed-loop harness.
    Run {
        #[arg(long, default_value = "assets/silero_vad.onnx")]
        vad_model: PathBuf,
        /// Optional WAV file to replay deterministically through Silero VAD instead of live WASAPI mic.
        #[arg(long)]
        wav: Option<PathBuf>,
        /// Optional WebSocket URL override (e.g., ws://127.0.0.1:PORT for mock loopback tests).
        #[arg(long)]
        ws_url: Option<String>,
        /// Run full DXGI + UIA + Silero VAD + WebSocket + grounding + Risk Gate + UIPI checks without calling SendInput.
        #[arg(long)]
        dry_run: bool,
        /// Exit cleanly after N completed turns (0 = continuous until Close, voice exit, or Ctrl+C).
        #[arg(long, default_value_t = 0)]
        max_turns: usize,
        /// Enable Layer 2 320x320 micro-grid crop-zoom refinement via Gemini Flash Lite.
        #[arg(long)]
        enable_crop_zoom: bool,
        /// Disable the Direct2D harness HUD overlay during this run.
        #[arg(long)]
        no_hud: bool,
        /// Opt-in to physical mouse/trackpad/keyboard takeover kill-switch hooks (disabled by default).
        #[arg(long)]
        enable_kill_switch: bool,
    },
    /// Preview the Direct2D click-through HUD overlay (status pill, highlight box, optional 2s risk countdown).
    Hud {
        #[arg(long, default_value_t = 2)]
        seconds: u64,
        #[arg(long)]
        demo_risk: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ActCommand {
    /// Click at normalized [0..1000] coordinates on the primary monitor.
    Click {
        #[arg(long)]
        x: f32,
        #[arg(long)]
        y: f32,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        control_type: Option<String>,
        #[arg(long)]
        double: bool,
    },
    /// Type text using hybrid KEYEVENTF_UNICODE (<=15 chars) or clipboard paste (>15 chars).
    Type {
        text: String,
        #[arg(long)]
        enter: bool,
    },
    /// Send a key chord such as `ctrl c` or `alt tab`.
    Chord {
        keys: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("glide_rs=info,ort=warn")),
        )
        .init();

    // Always enable Per-Monitor DPI v2 before touching monitors, DXGI, or SendInput.
    init_per_monitor_dpi_v2()?;

    let cli = Cli::parse();
    let cfg = Config::default();

    let command = cli.command.unwrap_or(Commands::Run {
        vad_model: PathBuf::from("assets/silero_vad.onnx"),
        wav: None,
        ws_url: None,
        dry_run: false,
        max_turns: 0,
        enable_crop_zoom: false,
        no_hud: false,
        enable_kill_switch: false,
    });

    match command {
        Commands::Doctor { vad_model, monitor } => run_doctor(&vad_model, monitor, &cfg),
        Commands::Bench {
            frames,
            format,
            monitor,
            quality,
            save_sample,
        } => run_bench(frames, format.into(), monitor, quality, save_sample),
        Commands::Uia {
            x,
            y,
            label,
            control_type,
            limit,
        } => run_uia(x, y, label, control_type, limit, &cfg),
        Commands::WatchKillSwitch { seconds, mouse_px } => {
            run_watch_kill_switch(seconds, mouse_px, cfg.esc_double_tap_ms)
        }
        Commands::Act {
            confirm_risk,
            action,
        } => run_act(action, confirm_risk, cfg),
        Commands::Run {
            vad_model,
            wav,
            ws_url,
            dry_run,
            max_turns,
            enable_crop_zoom,
            no_hud,
            enable_kill_switch,
        } => {
            run_live_harness(
                vad_model,
                wav,
                ws_url,
                dry_run,
                max_turns,
                enable_crop_zoom,
                no_hud,
                enable_kill_switch,
                cfg,
            )
            .await
        }
        Commands::Hud { seconds, demo_risk } => run_hud(seconds, demo_risk, &cfg),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live_harness(
    vad_model: PathBuf,
    wav: Option<PathBuf>,
    ws_url: Option<String>,
    dry_run: bool,
    max_turns: usize,
    enable_crop_zoom: bool,
    no_hud: bool,
    enable_kill_switch: bool,
    cfg: Config,
) -> Result<()> {
    let resolved_vad = resolve_asset_path(&vad_model);
    if !resolved_vad.exists() {
        anyhow::bail!("Silero VAD model not found at {}", resolved_vad.display());
    }

    let mut capturer = DxgiCapturer::new(cfg.monitor_index).context("DXGI init")?;
    let bounds = capturer.monitor_bounds();
    let mut encoder = FrameEncoder::new(cfg.target_width, cfg.target_height, cfg.jpeg_quality);

    let uia_guard = UiaWorkerGuard::start().context("UIA STA worker init")?;
    let uia = uia_guard.index();
    let _ = uia.fresh_snapshot(Duration::from_millis(1200), Duration::from_millis(300));

    let ks_guard = if enable_kill_switch {
        let guard = KillSwitchGuard::start(cfg.mouse_takeover_px, cfg.esc_double_tap_ms)?;
        guard.handle().arm();
        Some(guard)
    } else {
        None
    };
    let ks = ks_guard.as_ref().map(|g| g.handle());

    let barge_in = Arc::new(AtomicBool::new(false));
    let mic_muted = Arc::new(AtomicBool::new(false));
    let cancel_requested = Arc::new(AtomicBool::new(false));
    let (hud_cmd_tx, mut hud_cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HudCommand>();

    let _hud_guard = if !no_hud && cfg.enable_hud {
        let guard = HudOverlayGuard::start_with_commands(
            bounds,
            hud_cmd_tx,
            Some(Arc::clone(&cancel_requested)),
        )
        .context("Direct2D HUD overlay init")?;
        guard
            .handle()
            .set_status(HudPhase::Idle, "Glide · Ready");
        Some(guard)
    } else {
        None
    };
    let hud: Option<HudHandle> = _hud_guard.as_ref().map(|g| g.handle());

    let mut executor = Win32Executor::new(cfg.clone(), ks.clone())
        .with_uia(uia.clone())
        .with_barge_in(Arc::clone(&barge_in))
        .with_cancel_flag(Arc::clone(&cancel_requested));
    if let Some(ref h) = hud {
        executor = executor.with_hud(h.clone());
    }

    let refiner: Option<Arc<dyn CropZoomRefiner>> = if enable_crop_zoom {
        match GeminiFlashLiteRefiner::from_env_or_creds() {
            Ok(r) => Some(Arc::new(r)),
            Err(err) => {
                warn!(error = %err, "Crop-zoom enabled but Flash Lite refiner failed to initialize; continuing without Layer 2 refiner");
                None
            }
        }
    } else {
        None
    };

    let api_key = if ws_url.is_some() {
        resolve_creds_api_key().unwrap_or_else(|_| "mock-loopback-key".to_string())
    } else {
        resolve_creds_api_key()?
    };

    let live_cfg = GeminiLiveConfig {
        api_key,
        ws_url_override: ws_url,
        silent_act_mode: cfg.silent_act_mode,
        ..GeminiLiveConfig::default()
    };

    let (transport, mut events_rx) =
        WarmHandoverTransport::connect(live_cfg, Duration::from_secs(600), 120_000)
            .await
            .context("connect GeminiLiveTransport")?;

    // Push initial desktop frame so server context is warm before first utterance.
    let initial_raw = capturer.capture_or_cached(250)?;
    let initial_enc = encoder.encode_or_cached(&initial_raw, cfg.frame_format)?;
    transport.send_frame(&initial_enc).await?;
    info!(
        transport = transport.name(),
        width = initial_enc.width,
        height = initial_enc.height,
        bytes = initial_enc.bytes.len(),
        dry_run,
        max_turns,
        hud_enabled = hud.is_some(),
        "Live harness initialized and initial desktop frame pushed"
    );

    let (vad_tx, mut vad_rx) = tokio::sync::mpsc::channel::<VadEvent>(128);

    let mut _mic_guard: Option<MicCaptureGuard> = None;
    let mut wav_thread: Option<std::thread::JoinHandle<()>> = None;

    if let Some(wav_rel) = wav {
        let wav_path = resolve_input_file(&wav_rel);
        let mut samples = load_wav_mono_16khz(&wav_path)?;
        // Append 600 ms of trailing silence so Silero VAD closes the utterance cleanly.
        samples.extend(std::iter::repeat_n(0i16, 9600));
        let mut vad = SileroVadProcessor::new(&resolved_vad, VadConfig::default())?;
        let wav_barge_in = Arc::clone(&barge_in);
        info!(path = %wav_path.display(), samples = samples.len(), "Starting deterministic WAV replay through Silero VAD");
        wav_thread = Some(
            std::thread::Builder::new()
                .name("glide-wav-vad".to_string())
                .spawn(move || {
                    for frame in samples.chunks(VAD_FRAME_SAMPLES) {
                        match vad.push_samples(frame) {
                            Ok(evs) => {
                                for ev in evs {
                                    if matches!(ev, VadEvent::SpeechStart { .. }) {
                                        wav_barge_in.store(true, Ordering::Release);
                                    }
                                    if vad_tx.blocking_send(ev).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "WAV Silero VAD inference error");
                                return;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(32));
                    }
                })
                .context("spawn glide-wav-vad thread")?,
        );
    } else {
        let guard = MicCaptureGuard::start(
            &resolved_vad,
            VadConfig::default(),
            vad_tx,
            Some(Arc::clone(&barge_in)),
            Some(Arc::clone(&mic_muted)),
        )?;
        info!(
            device = %guard.device_name,
            sample_rate = guard.device_sample_rate,
            channels = guard.device_channels,
            "WASAPI microphone capture armed"
        );
        _mic_guard = Some(guard);
    }

    let mut vad_open = true;
    let mut vad_speaking = false;
    let mut tool_in_flight = false;
    let mut turns_completed = 0usize;
    let mut turn_tool_calls = 0usize;
    let mut turn_suppressed_audio_bytes = 0usize;
    let mut turn_input_transcript = String::new();
    let mut turn_output_transcript = String::new();
    let mut t_speech_end: Option<Instant> = None;
    let mut t_prev_tool_resp: Option<Instant> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_millis(1500));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ks_poll = tokio::time::interval(Duration::from_millis(50));
    ks_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            maybe_cmd = hud_cmd_rx.recv() => {
                match maybe_cmd {
                    Some(HudCommand::ToggleMute) => {
                        let now_muted = !mic_muted.load(Ordering::Acquire);
                        mic_muted.store(now_muted, Ordering::Release);
                        info!(muted = now_muted, "Harness microphone mute toggled");
                        if now_muted && vad_speaking {
                            vad_speaking = false;
                            barge_in.store(false, Ordering::Release);
                            let _ = transport.send_activity_end().await;
                        }
                        if let Some(ref h) = hud {
                            h.set_muted(now_muted);
                            if !tool_in_flight && !vad_speaking {
                                let label = if now_muted {
                                    "Glide · Muted"
                                } else {
                                    "Glide · Ready"
                                };
                                h.set_status(HudPhase::Idle, label);
                            }
                        }
                    }
                    Some(HudCommand::CancelExecution) => {
                        info!("User clicked Stop/Cancel on harness bar");
                        cancel_requested.store(true, Ordering::Release);
                        barge_in.store(false, Ordering::Release);
                        tool_in_flight = false;
                        turn_tool_calls = 0;
                        turn_output_transcript.clear();
                        if let Some(ref h) = hud {
                            h.clear_response();
                            h.clear_agent_cursor();
                            h.set_status(HudPhase::Idle, "Glide · Cancelled");
                        }
                    }
                    Some(HudCommand::CloseHarness) => {
                        info!("User clicked Close on harness bar — shutting down cleanly");
                        if let Some(ref h) = hud {
                            h.set_status(HudPhase::Idle, "Glide · Closing...");
                        }
                        break;
                    }
                    None => {}
                }
            }
            maybe_vad = vad_rx.recv(), if vad_open => {
                match maybe_vad {
                    Some(VadEvent::SpeechStart { preroll_pcm16 }) => {
                        if mic_muted.load(Ordering::Acquire) {
                            continue;
                        }
                        vad_speaking = true;
                        barge_in.store(true, Ordering::Release);
                        cancel_requested.store(false, Ordering::Release);
                        turn_tool_calls = 0;
                        turn_suppressed_audio_bytes = 0;
                        turn_input_transcript.clear();
                        turn_output_transcript.clear();
                        if let Some(ref h) = hud {
                            h.clear_response();
                            h.set_status(HudPhase::Listening, "Listening...");
                        }
                        uia.request_refresh();

                        // Send activityStart immediately, followed by a fresh desktop frame and pre-roll audio.
                        transport.send_activity_start().await?;
                        let raw = tokio::task::block_in_place(|| capturer.capture_or_cached(20))?;
                        let enc = encoder.encode_or_cached(&raw, cfg.frame_format)?;
                        transport.send_frame(&enc).await?;

                        for chunk in preroll_pcm16.chunks(VAD_CHUNK_SAMPLES) {
                            transport.send_audio_pcm16(chunk).await?;
                        }
                        info!(preroll_samples = preroll_pcm16.len(), "VAD SpeechStart -> sent activityStart + frame + preroll");
                    }
                    Some(VadEvent::SpeechChunk { pcm16 }) => {
                        if !mic_muted.load(Ordering::Acquire) && vad_speaking {
                            transport.send_audio_pcm16(&pcm16).await?;
                        }
                    }
                    Some(VadEvent::SpeechEnd { duration_ms }) => {
                        if !vad_speaking {
                            continue;
                        }
                        vad_speaking = false;
                        barge_in.store(false, Ordering::Release);
                        if let Some(ref h) = hud {
                            if mic_muted.load(Ordering::Acquire) {
                                h.set_status(HudPhase::Idle, "Glide · Muted");
                            } else {
                                h.set_status(HudPhase::Thinking, "Thinking...");
                            }
                        }
                        transport.send_activity_end().await?;
                        t_speech_end = Some(Instant::now());
                        info!(duration_ms = format!("{duration_ms:.1}"), "VAD SpeechEnd -> sent activityEnd");
                    }
                    None => {
                        vad_open = false;
                        debug!("VAD channel closed (WAV replay finished); awaiting remaining model turns");
                    }
                }
            }
            maybe_tr = events_rx.recv() => {
                match maybe_tr {
                    Some(TransportEvent::HarnessControl {
                        call_id,
                        tool_name,
                        command,
                        reason,
                        extra_calls,
                    }) => {
                        info!(?command, ?reason, %tool_name, "Received HarnessControl tool call");
                        let cur_uia = uia.latest();
                        let foreground_window = Some(cur_uia.foreground_title.trim().to_string())
                            .filter(|t| !t.is_empty());
                        match command {
                            HarnessCommand::CancelExecution => {
                                tool_in_flight = false;
                                barge_in.store(false, Ordering::Release);
                                cancel_requested.store(false, Ordering::Release);
                                let feedback = ToolFeedback {
                                    call_id,
                                    tool_name,
                                    status: "cancelled".to_string(),
                                    foreground_window,
                                    focused_control: cur_uia.focused_control.clone(),
                                    screen_updated: false,
                                    detail: reason
                                        .clone()
                                        .unwrap_or_else(|| "Execution cancelled by user".to_string()),
                                    nearest_elements: Vec::new(),
                                    extra_calls_to_ack: extra_calls,
                                };
                                let _ = transport.send_tool_feedback(&feedback, None).await;
                                if let Some(ref h) = hud {
                                    h.clear_agent_cursor();
                                    h.set_status(HudPhase::Idle, "Glide · Cancelled");
                                }
                            }
                            HarnessCommand::CloseHarness => {
                                let feedback = ToolFeedback {
                                    call_id,
                                    tool_name,
                                    status: "closing".to_string(),
                                    foreground_window,
                                    focused_control: cur_uia.focused_control.clone(),
                                    screen_updated: false,
                                    detail: reason
                                        .clone()
                                        .unwrap_or_else(|| "Closing Glide harness cleanly".to_string()),
                                    nearest_elements: Vec::new(),
                                    extra_calls_to_ack: extra_calls,
                                };
                                let _ = transport.send_tool_feedback(&feedback, None).await;
                                if let Some(ref h) = hud {
                                    h.clear_agent_cursor();
                                    h.set_status(HudPhase::Idle, "Glide · Closing...");
                                }
                                tokio::time::sleep(Duration::from_millis(180)).await;
                                break;
                            }
                        }
                    }
                    Some(TransportEvent::ToolCall { call_id, tool_name, action, extra_calls }) => {
                        if let Some(ref ks_handle) = ks {
                            if ks_handle.is_tripped() {
                                let trip_reason = ks_handle.trip_reason();
                                warn!(reason = ?trip_reason, "Kill switch tripped before executing toolCall");
                                if let Some(ref h) = hud {
                                    h.set_status(
                                        HudPhase::PausedKillSwitch,
                                        format!(
                                            "Paused: {}",
                                            trip_reason.as_deref().unwrap_or("kill switch tripped")
                                        ),
                                    );
                                }
                                break;
                            }
                        }
                        if cancel_requested.load(Ordering::Acquire) {
                            info!(%call_id, %tool_name, "Skipped queued toolCall after user Stop/Cancel");
                            let cur_uia = uia.latest();
                            let foreground_window = Some(cur_uia.foreground_title.trim().to_string())
                                .filter(|t| !t.is_empty());
                            let feedback = ToolFeedback {
                                call_id,
                                tool_name,
                                status: "cancelled_by_user".to_string(),
                                foreground_window,
                                focused_control: cur_uia.focused_control.clone(),
                                screen_updated: false,
                                detail: "User cancelled execution from Glide harness bar".to_string(),
                                nearest_elements: Vec::new(),
                                extra_calls_to_ack: extra_calls,
                            };
                            transport.send_tool_feedback(&feedback, None).await?;
                            tool_in_flight = false;
                            continue;
                        }
                        if vad_speaking || barge_in.load(Ordering::Acquire) {
                            warn!(
                                %call_id,
                                %tool_name,
                                "Skipped stale toolCall due to active voice barge-in"
                            );
                            let cur_uia = uia.latest();
                            let foreground_window = Some(cur_uia.foreground_title.trim().to_string())
                                .filter(|t| !t.is_empty());
                            let feedback = ToolFeedback {
                                call_id,
                                tool_name,
                                status: "interrupted_by_voice_barge_in".to_string(),
                                foreground_window,
                                focused_control: cur_uia.focused_control.clone(),
                                screen_updated: false,
                                detail: "Skipped stale toolCall due to active voice barge-in"
                                    .to_string(),
                                nearest_elements: Vec::new(),
                                extra_calls_to_ack: extra_calls,
                            };
                            transport.send_tool_feedback(&feedback, None).await?;
                            tool_in_flight = false;
                            if let Some(ref h) = hud {
                                h.set_status(HudPhase::Listening, "Listening...");
                            }
                            continue;
                        }
                        tool_in_flight = true;
                        turn_tool_calls += 1;
                        barge_in.store(false, Ordering::Release);
                        if let Some(ref h) = hud {
                            h.set_status(HudPhase::Acting, format!("Running {tool_name}..."));
                        }

                        let latency_ms = t_prev_tool_resp
                            .or(t_speech_end)
                            .map(|t| t.elapsed().as_secs_f64() * 1000.0);
                        let heard = turn_input_transcript.trim().to_string();
                        if !heard.is_empty() {
                            turn_input_transcript.clear();
                            info!(
                                %call_id,
                                %tool_name,
                                latency_ms = latency_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "n/a".into()),
                                extra_batched = extra_calls.len(),
                                heard = %heard,
                                ?action,
                                "Received ToolCall"
                            );
                        } else {
                            info!(
                                %call_id,
                                %tool_name,
                                latency_ms = latency_ms.map(|v| format!("{v:.1}")).unwrap_or_else(|| "n/a".into()),
                                extra_batched = extra_calls.len(),
                                ?action,
                                "Received ToolCall"
                            );
                        }

                        let pre_uia = uia.latest();
                        let raw_for_zoom = if refiner.is_some() {
                            tokio::task::block_in_place(|| capturer.capture_or_cached(10)).ok()
                        } else {
                            None
                        };
                        let refined_action = maybe_refine_click_crop_zoom(
                            &action,
                            bounds,
                            Some(&uia),
                            raw_for_zoom.as_ref(),
                            &encoder,
                            refiner.as_deref(),
                        )
                        .await;

                        if dry_run {
                            let (outcome, resolved_px) = executor.dry_run_action(&refined_action, bounds);
                            info!(?outcome, ?resolved_px, "Dry-run evaluated action (SendInput skipped)");
                            let raw = tokio::task::block_in_place(|| capturer.capture_or_cached(20))?;
                            let enc = encoder.encode_or_cached(&raw, cfg.frame_format)?;
                            let cur_uia = uia.latest();
                            let is_ok = matches!(outcome, ExecutionOutcome::Ok { .. });
                            let feedback: ToolFeedback = build_feedback_from_observation(
                                &call_id,
                                &tool_name,
                                extra_calls,
                                &outcome,
                                Some(&cur_uia),
                                is_ok,
                                false,
                                resolved_px,
                                bounds,
                            );
                            transport.send_tool_feedback(&feedback, Some(&enc)).await?;
                        } else {
                            // Flush stale DXGI dirty rects from speech/logging before SendInput so
                            // settle_post_action only measures post-action visual changes.
                            let _ = tokio::task::block_in_place(|| capturer.acquire_next_frame(0));
                            let (outcome, action_point) = tokio::task::block_in_place(|| {
                                executor.execute_with_point(&refined_action, bounds, None, false)
                            });
                            let settle = tokio::task::block_in_place(|| {
                                settle_post_action(
                                    &mut capturer,
                                    &mut encoder,
                                    Some(&uia),
                                    Some(&pre_uia),
                                    &refined_action,
                                    &outcome,
                                    &call_id,
                                    &tool_name,
                                    extra_calls,
                                    action_point,
                                    bounds,
                                    cfg.frame_format,
                                    ks.as_ref(),
                                    Some(&barge_in),
                                )
                            })?;
                            info!(
                                status = %settle.feedback.status,
                                screen_updated = settle.feedback.screen_updated,
                                settle_ms = format!("{:.1}", settle.settle_ms),
                                detail = %settle.feedback.detail,
                                "Executed and settled action -> sending atomic multimodal toolResponse"
                            );
                            transport
                                .send_tool_feedback(&settle.feedback, settle.settled_frame.as_ref())
                                .await?;
                        }

                        if let Some(ref ks_handle) = ks {
                            if ks_handle.is_tripped() {
                                if let Some(ref h) = hud {
                                    h.set_status(
                                        HudPhase::PausedKillSwitch,
                                        format!(
                                            "Paused: {}",
                                            ks_handle
                                                .trip_reason()
                                                .unwrap_or_else(|| "kill switch tripped".to_string())
                                        ),
                                    );
                                }
                                t_prev_tool_resp = Some(Instant::now());
                                continue;
                            }
                        }

                        if cancel_requested.load(Ordering::Acquire) {
                            tool_in_flight = false;
                            if let Some(ref h) = hud {
                                h.set_status(HudPhase::Idle, "Glide · Cancelled");
                            }
                        } else if vad_speaking || barge_in.load(Ordering::Acquire) {
                            if let Some(ref h) = hud {
                                h.set_status(HudPhase::Listening, "Listening...");
                            }
                        } else if let Some(ref h) = hud {
                            h.set_status(HudPhase::Thinking, "Verifying step...");
                        }

                        t_prev_tool_resp = Some(Instant::now());
                    }
                    Some(TransportEvent::InputTranscript { text }) => {
                        turn_input_transcript.push_str(&text);
                    }
                    Some(TransportEvent::ModelText {
                        text,
                        is_transcription,
                    }) => {
                        debug!(is_transcription, text = %text, "Received model text / output transcription");
                        turn_output_transcript.push_str(&text);
                        if !cancel_requested.load(Ordering::Acquire) {
                            let full = turn_output_transcript.trim();
                            if !full.is_empty() {
                                if let Some(ref h) = hud {
                                    h.set_response(full);
                                }
                            }
                        }
                    }
                    Some(TransportEvent::TurnComplete) => {
                        tool_in_flight = false;
                        turns_completed += 1;
                        t_prev_tool_resp = None;
                        let suppressed_audio_ms = (turn_suppressed_audio_bytes as f64) / 48.0;
                        let heard = turn_input_transcript.trim();
                        if !heard.is_empty() {
                            info!(turns_completed, heard = %heard, "Transcript of user speech");
                        }
                        let said = turn_output_transcript.trim();
                        let idle_label = if mic_muted.load(Ordering::Acquire) {
                            "Glide · Muted"
                        } else {
                            "Glide · Ready"
                        };
                        if turn_tool_calls == 0 {
                            warn!(
                                turns_completed,
                                suppressed_audio_bytes = turn_suppressed_audio_bytes,
                                suppressed_audio_ms = format!("{suppressed_audio_ms:.0}"),
                                said = %said,
                                "Model turn completed with 0 tool calls (model spoke or paused without acting)"
                            );
                            if let Some(ref h) = hud {
                                if !vad_speaking {
                                    if !said.is_empty() && !cancel_requested.load(Ordering::Acquire) {
                                        h.set_response(said);
                                    }
                                    h.set_status(HudPhase::Idle, idle_label);
                                }
                            }
                        } else {
                            if !said.is_empty() || turn_suppressed_audio_bytes > 0 {
                                info!(
                                    turns_completed,
                                    turn_tool_calls,
                                    suppressed_audio_ms = format!("{suppressed_audio_ms:.0}"),
                                    said = %said,
                                    "Model turn complete"
                                );
                            } else {
                                info!(turns_completed, turn_tool_calls, "Model turn complete");
                            }
                            if let Some(ref h) = hud {
                                if !vad_speaking {
                                    if !said.is_empty() && !cancel_requested.load(Ordering::Acquire) {
                                        h.set_response(said);
                                    }
                                    h.set_status(HudPhase::Idle, idle_label);
                                }
                            }
                        }
                        turn_tool_calls = 0;
                        turn_suppressed_audio_bytes = 0;
                        turn_input_transcript.clear();
                        turn_output_transcript.clear();
                        if max_turns > 0 && turns_completed >= max_turns {
                            info!(max_turns, "Reached max_turns; exiting cleanly");
                            break;
                        }
                    }
                    Some(TransportEvent::AudioSuppressed { bytes }) => {
                        turn_suppressed_audio_bytes =
                            turn_suppressed_audio_bytes.saturating_add(bytes);
                        debug!(bytes, "Silent Act Mode suppressed outbound model audio");
                    }
                    Some(TransportEvent::Usage { image_tokens, audio_tokens, total_tokens }) => {
                        info!(image_tokens, audio_tokens, total_tokens, "Gemini Live usage");
                    }
                    Some(TransportEvent::Closed { reason }) => {
                        warn!(%reason, "ModelTransport closed");
                        break;
                    }
                    None => {
                        info!("ModelTransport event stream ended");
                        break;
                    }
                }
            }
            _ = heartbeat.tick() => {
                if !vad_speaking && !tool_in_flight {
                    if let Ok(AcquireOutcome::Frame(raw)) =
                        tokio::task::block_in_place(|| capturer.acquire_next_frame(0))
                    {
                        if !raw.dirty_rects.is_empty() {
                            let enc = encoder.encode_or_cached(&raw, cfg.frame_format)?;
                            transport.send_frame(&enc).await?;
                        }
                    }
                    match transport.maybe_rotate_while_idle(None).await {
                        Ok(true) => info!("Rotated Gemini Live session cleanly via warm handover"),
                        Ok(false) => {}
                        Err(err) => warn!(error = %err, "Idle warm handover attempt failed"),
                    }
                }
            }
            _ = ks_poll.tick(), if ks.is_some() => {
                if let Some(ref ks_handle) = ks {
                    if ks_handle.is_tripped() {
                        let trip_reason = ks_handle.trip_reason();
                        warn!(reason = ?trip_reason, "Physical kill switch tripped — aborting live harness");
                        if let Some(ref h) = hud {
                            h.set_status(
                                HudPhase::PausedKillSwitch,
                                format!(
                                    "Paused: {}",
                                    trip_reason.unwrap_or_else(|| "kill switch tripped".to_string())
                                ),
                            );
                        }
                        break;
                    }
                }
            }
            _ = &mut ctrl_c => {
                info!("Ctrl+C received — shutting down live harness cleanly");
                break;
            }
        }
    }

    let _ = transport.close().await;
    drop(_mic_guard);
    if let Some(jh) = wav_thread {
        let _ = jh.join();
    }
    drop(_hud_guard);
    drop(uia_guard);
    drop(ks_guard);
    Ok(())
}

fn resolve_input_file(rel: &Path) -> PathBuf {
    if rel.exists() {
        return rel.to_path_buf();
    }
    if let Some(s) = rel.to_str() {
        if let Some(found) = resolve_creds_path(s) {
            return found;
        }
    }
    resolve_asset_path(rel)
}

fn run_doctor(vad_model: &PathBuf, monitor: u32, cfg: &Config) -> Result<()> {
    println!("=== glide-rs Doctor ===");
    println!("[OK] DPI Awareness: Per-Monitor DPI v2 initialized");

    let mut capturer = DxgiCapturer::new(monitor).context("DXGI Desktop Duplication init")?;
    let (w, h) = capturer.dimensions();
    let b = capturer.monitor_bounds();
    println!(
        "[OK] DXGI Output {monitor}: {w}x{h} bounds=({}, {}) -> ({}, {})",
        b.left, b.top, b.right, b.bottom
    );

    let frame = capturer.capture_or_cached(250)?;
    let mut encoder = FrameEncoder::new(cfg.target_width, cfg.target_height, cfg.jpeg_quality);
    let encoded = encoder.encode(&frame, cfg.frame_format)?;
    println!(
        "[OK] Frame Pipeline ({}): capture={:.2} ms | dirty_rects={} | resize={:.2} ms | encode={:.2} ms | size={} B ({}x{})",
        cfg.frame_format.mime_type(),
        frame.capture_ms,
        frame.dirty_rects.len(),
        encoded.resize_ms,
        encoded.encode_ms,
        encoded.bytes.len(),
        encoded.width,
        encoded.height
    );

    let uia_guard = UiaWorkerGuard::start().context("UIA COM STA worker init")?;
    let uia_snap = uia_guard
        .index()
        .fresh_snapshot(Duration::from_millis(250), Duration::from_secs(3));
    println!(
        "[OK] UIA STA Worker: hwnd=0x{:X} title={:?} elements={} scan={:.2} ms focused={:?}",
        uia_snap.foreground_hwnd,
        uia_snap.foreground_title,
        uia_snap.elements.len(),
        uia_snap.scan_ms,
        uia_snap.focused_control
    );
    drop(uia_guard);

    let ks_guard = KillSwitchGuard::start(cfg.mouse_takeover_px, cfg.esc_double_tap_ms)?;
    let ks = ks_guard.handle();
    ks.arm();

    // Smoke-test a non-zero offset (>30 px) injected SendInput move and restore original cursor position,
    // verifying WH_MOUSE_LL re-anchors automatically and never falsely trips the kill switch.
    let exec = Win32Executor::new(cfg.clone(), Some(ks.clone()));
    let mut orig_pt = windows::Win32::Foundation::POINT::default();
    let have_orig = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut orig_pt).is_ok()
    };
    struct CursorRestoreGuard<'a> {
        exec: &'a Win32Executor,
        orig_pt: Option<windows::Win32::Foundation::POINT>,
    }
    impl Drop for CursorRestoreGuard<'_> {
        fn drop(&mut self) {
            if let Some(pt) = self.orig_pt {
                let _ = self.exec.move_physical(pt.x, pt.y);
            }
        }
    }
    let _restore_guard = CursorRestoreGuard {
        exec: &exec,
        orig_pt: have_orig.then_some(orig_pt),
    };

    let target_x = if orig_pt.x + 60 < b.right {
        orig_pt.x + 60
    } else {
        (orig_pt.x - 60).max(b.left)
    };
    if let Err(err) = exec.move_physical(target_x, orig_pt.y) {
        anyhow::bail!("KillSwitch smoke move_physical failed: {err:?}");
    }
    std::thread::sleep(Duration::from_millis(10));
    if let Err(err) = exec.move_physical(orig_pt.x, orig_pt.y) {
        anyhow::bail!("KillSwitch smoke restore move_physical failed: {err:?}");
    }
    std::thread::sleep(Duration::from_millis(10));
    if ks.is_tripped() {
        anyhow::bail!(
            "KillSwitch falsely tripped on injected SendInput: {:?}",
            ks.trip_reason()
        );
    }
    drop(_restore_guard);
    drop(ks_guard);
    println!(
        "[OK] Kill-Switch Hooks: WH_MOUSE_LL + WH_KEYBOARD_LL installed, re-anchored on injected SendInput ({} -> {} -> {}), and unhooked cleanly (threshold={} px, esc={} ms)",
        orig_pt.x, target_x, orig_pt.x, cfg.mouse_takeover_px, cfg.esc_double_tap_ms
    );

    let uipi = is_foreground_window_uipi_blocked();
    println!("[OK] Foreground UIPI Elevated Check: elevated={uipi}");

    let resolved_vad = resolve_asset_path(vad_model);
    let audio_report = audio::doctor_check(&resolved_vad)?;
    println!(
        "[OK] WASAPI Input (cpal): {:?}",
        audio_report.default_input_device
    );
    println!(
        "[OK] Silero VAD ONNX (ort): loaded={} inputs={:?} outputs={:?}",
        audio_report.silero_vad_loaded,
        audio_report.silero_vad_inputs,
        audio_report.silero_vad_outputs
    );

    let hud_guard = HudOverlayGuard::start(b).context("Direct2D HUD overlay init")?;
    let hud = hud_guard.handle();
    if !hud.is_capture_excluded() {
        anyhow::bail!("Direct2D HUD WDA_EXCLUDEFROMCAPTURE verification failed");
    }
    hud.set_status(HudPhase::Listening, "Doctor Probe • Listening");
    hud.set_target(
        "Doctor Probe • Highlight",
        Some(RectPx {
            left: b.left + 80,
            top: b.top + 80,
            right: (b.left + 260).min(b.right),
            bottom: (b.top + 130).min(b.bottom),
        }),
        Some("Doctor Target"),
    );
    std::thread::sleep(Duration::from_millis(40));
    drop(hud_guard);
    println!(
        "[OK] Direct2D HUD Overlay: {w}x{h} click-through layered window rendered cleanly (WDA_EXCLUDEFROMCAPTURE=true)"
    );

    Ok(())
}

fn run_hud(seconds: u64, demo_risk: bool, cfg: &Config) -> Result<()> {
    let bounds = monitor_bounds_or_primary(cfg.monitor_index);
    let hud_guard = HudOverlayGuard::start(bounds).context("start Direct2D HUD preview")?;
    let hud = hud_guard.handle();

    let (cx, cy) = bounds.center();
    let sample_box = RectPx {
        left: cx - 120,
        top: cy - 32,
        right: cx + 120,
        bottom: cy + 32,
    };

    if demo_risk {
        let pre_ms = if seconds >= 2 { 350 } else { 150 };
        hud.set_target(
            "Preview · High-Impact Control",
            Some(sample_box),
            Some("Delete Workspace"),
        );
        hud.set_agent_cursor(cx, cy, true, Some("Delete Workspace"));
        std::thread::sleep(Duration::from_millis(pre_ms));

        let outcome = run_cancelable_risk_countdown(
            Duration::from_secs(seconds.max(1)),
            "click target 'Delete Workspace' matched high-impact verb 'delete'",
            Some(sample_box),
            Some("Delete Workspace"),
            Some(&hud),
            None,
            None,
            None,
        );
        println!(
            "[OK] Direct2D HUD preview complete (demo_risk=true, seconds={seconds}, WDA_EXCLUDEFROMCAPTURE={}, outcome={outcome:?})",
            hud.is_capture_excluded()
        );
    } else {
        let total_ms = seconds.max(1) * 1000;
        let half_ms = total_ms / 2;
        hud.set_status(HudPhase::Listening, "Listening...");
        hud.set_response("Glide is ready. Full responses wrap cleanly in this card without being cut off in the top bar.");
        std::thread::sleep(Duration::from_millis(half_ms));
        hud.set_target(
            "Click \"Export CSV\"",
            Some(sample_box),
            Some("Export CSV"),
        );
        hud.set_agent_cursor(cx, cy, true, Some("Export CSV"));
        std::thread::sleep(Duration::from_millis(total_ms - half_ms));
        println!(
            "[OK] Direct2D HUD preview complete (demo_risk=false, seconds={seconds}, WDA_EXCLUDEFROMCAPTURE={})",
            hud.is_capture_excluded()
        );
    }

    drop(hud_guard);
    Ok(())
}

fn resolve_asset_path(rel: &Path) -> PathBuf {
    if rel.exists() {
        return rel.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let direct = exe_dir.join(rel);
            if direct.exists() {
                return direct;
            }
            if let Some(repo_root) = exe_dir.parent().and_then(|p| p.parent()) {
                let nested = repo_root.join(rel);
                if nested.exists() {
                    return nested;
                }
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn run_bench(
    frames: usize,
    format: ImageFormat,
    monitor: u32,
    quality: u8,
    save_sample: Option<PathBuf>,
) -> Result<()> {
    let mut capturer = DxgiCapturer::new(monitor)?;
    let mut encoder = FrameEncoder::new(1280, 720, quality);

    // Warm up DXGI initial desktop acquisition.
    let warmup = capturer.capture_or_cached(250)?;
    let _ = encoder.encode(&warmup, format)?;

    let mut fresh_capture_times = Vec::with_capacity(frames);
    let mut cached_frames = 0usize;
    let mut total_dirty_rects = 0usize;
    let mut resize_times = Vec::with_capacity(frames);
    let mut encode_times = Vec::with_capacity(frames);
    let mut sizes = Vec::with_capacity(frames);
    let mut recoveries = 0usize;
    let mut last_bytes = Vec::new();

    for _ in 0..frames {
        let raw = capturer.capture_or_cached(1)?;
        if raw.recovered_access_lost {
            recoveries += 1;
        }
        if raw.capture_ms > 0.0 {
            fresh_capture_times.push(raw.capture_ms);
            total_dirty_rects += raw.dirty_rects.len();
        } else {
            cached_frames += 1;
        }
        let enc = encoder.encode(&raw, format)?;

        resize_times.push(enc.resize_ms);
        encode_times.push(enc.encode_ms);
        sizes.push(enc.bytes.len());
        last_bytes = enc.bytes;
    }

    if let Some(path) = save_sample {
        std::fs::write(&path, &last_bytes)
            .with_context(|| format!("write sample frame to {}", path.display()))?;
        info!(path = %path.display(), bytes = last_bytes.len(), "Saved sample frame");
    }

    let avg_fresh_capture_ms = mean(&fresh_capture_times);
    let avg_resize_ms = mean(&resize_times);
    let avg_encode_ms = mean(&encode_times);
    let stats = FrameBenchStats {
        format: format.mime_type().to_string(),
        samples: frames,
        fresh_dxgi_frames: fresh_capture_times.len(),
        cached_static_frames: cached_frames,
        total_dirty_rects,
        avg_fresh_capture_ms,
        p50_fresh_capture_ms: percentile(&fresh_capture_times, 0.50),
        p95_fresh_capture_ms: percentile(&fresh_capture_times, 0.95),
        avg_resize_ms,
        avg_encode_ms,
        avg_pipeline_ms: avg_fresh_capture_ms + avg_resize_ms + avg_encode_ms,
        avg_bytes: if sizes.is_empty() {
            0
        } else {
            sizes.iter().sum::<usize>() / sizes.len()
        },
        access_lost_recoveries: recoveries,
    };

    println!("{}", serde_json::to_string_pretty(&stats)?);
    Ok(())
}

fn run_watch_kill_switch(seconds: u64, mouse_px: i32, esc_ms: u64) -> Result<()> {
    let guard = KillSwitchGuard::start(mouse_px, esc_ms)?;
    let ks = guard.handle();
    ks.arm();
    println!(
        "Kill-switch armed for {seconds}s (move physical mouse >{mouse_px} px, click, or double-tap Esc)..."
    );

    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if ks.is_tripped() {
            println!("TRIPPED: {:?}", ks.trip_reason());
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    println!("Timed out cleanly with no physical takeover detected.");
    Ok(())
}

#[derive(Serialize)]
struct UiaCliReport<'a> {
    foreground_hwnd: isize,
    foreground_title: &'a str,
    focused_control: Option<&'a str>,
    scan_ms: f64,
    total_elements: usize,
    elements: Vec<&'a UiElement>,
    snap_resolution: Option<SnapResolution>,
}

fn monitor_bounds_or_primary(monitor_index: u32) -> RectPx {
    if let Ok(cap) = DxgiCapturer::new(monitor_index) {
        return cap.monitor_bounds();
    }
    unsafe {
        RectPx {
            left: 0,
            top: 0,
            right: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
            )
            .max(1),
            bottom: windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
            )
            .max(1),
        }
    }
}

fn run_uia(
    x: Option<f32>,
    y: Option<f32>,
    label: Option<String>,
    control_type: Option<String>,
    limit: usize,
    cfg: &Config,
) -> Result<()> {
    let bounds = monitor_bounds_or_primary(cfg.monitor_index);
    let uia_guard = UiaWorkerGuard::start().context("UIA COM STA worker init")?;
    let snap = uia_guard
        .index()
        .fresh_snapshot(Duration::from_millis(250), Duration::from_secs(3));

    let snap_resolution = if x.is_some() || y.is_some() || label.is_some() || control_type.is_some()
    {
        let (raw_px, raw_py) = normalized_to_physical(x.unwrap_or(500.0), y.unwrap_or(500.0), bounds);
        Some(resolve_click_target(
            raw_px,
            raw_py,
            label.as_deref(),
            control_type.as_deref(),
            &snap,
        ))
    } else {
        None
    };

    let report = UiaCliReport {
        foreground_hwnd: snap.foreground_hwnd,
        foreground_title: &snap.foreground_title,
        focused_control: snap.focused_control.as_deref(),
        scan_ms: snap.scan_ms,
        total_elements: snap.elements.len(),
        elements: snap.elements.iter().take(limit).collect(),
        snap_resolution,
    };

    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn run_act(cmd: ActCommand, confirm_risk: bool, cfg: Config) -> Result<()> {
    let capturer = DxgiCapturer::new(cfg.monitor_index)?;
    let bounds = capturer.monitor_bounds();
    let guard = KillSwitchGuard::start(cfg.mouse_takeover_px, cfg.esc_double_tap_ms)?;
    let ks = guard.handle();
    ks.arm();

    let uia_guard = UiaWorkerGuard::start()?;
    let uia = uia_guard.index();
    let _ = uia.fresh_snapshot(Duration::from_millis(250), Duration::from_millis(250));

    let executor = Win32Executor::new(cfg, Some(ks)).with_uia(uia);
    let action = match cmd {
        ActCommand::Click {
            x,
            y,
            label,
            control_type,
            double,
        } => Action::Click {
            x,
            y,
            target_label: label,
            control_type,
            button: MouseButton::Left,
            double_click: double,
        },
        ActCommand::Type { text, enter } => Action::TypeText {
            text,
            press_enter: enter,
        },
        ActCommand::Chord { keys } => Action::KeyChord { keys },
    };

    let outcome = executor.execute_with_context(&action, bounds, None, confirm_risk);
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / (values.len() as f64)
    }
}

fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
