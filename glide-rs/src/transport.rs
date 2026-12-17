use crate::core::{
    decode_base64, encode_base64, resolve_creds_api_key, sanitize_url_for_log, Action, EncodedFrame,
    MouseButton,
};
use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwap;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const GEMINI_LIVE_DEFAULT_WS_ENDPOINT: &str =
    "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const GEMINI_LIVE_DEFAULT_MODEL: &str = "models/gemini-4-live";
pub const GEMINI_FLASH_LITE_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash-lite:generateContent";

const DEFAULT_SYSTEM_INSTRUCTION: &str = "\
You are Glide, an action-first Windows desktop GUI automation harness. Listen carefully to the \
user's spoken instruction and inspect the live desktop video frames. Execute actions immediately \
and strictly ONE step at a time by calling the declared tools (click, type_text, key_chord, \
scroll, move_cursor) with normalized coordinates [0..1000] across the captured monitor \
(x=0..1000 left-to-right, y=0..1000 top-to-bottom), always filling accurate target_label and \
control_type for click calls. Wait for the atomic toolResponse with the updated screen frame \
before issuing any follow-up step.\n\
Harness control rules:\n\
- If the user says stop, cancel, abort, never mind, or hold on, immediately call cancel_execution.\n\
- If the user says bye, goodbye, close, close yourself, quit, exit, or shut down, immediately call close_harness.\n\
Action-first execution rules:\n\
- Do NOT narrate routine steps, do NOT ask permission for routine clicks/typing, and do NOT chat while executing.\n\
- Only respond with speech/text if the user asks a direct question, requests an explanation, or if you hit an unrecoverable blocker.\n\
Prefer deterministic keyboard actions over clicking tiny icons whenever a standard Windows shortcut applies:\n\
- To open Start: call key_chord([\"win\"]) instead of clicking the Start button.\n\
- To launch or switch to an app: call key_chord([\"win\"]), wait for Start to appear, then call type_text(text=\"<app name>\", press_enter=true) — or click its clearly visible labeled button.\n\
- In web browsers: use key_chord([\"ctrl\", \"l\"]) then type_text(..., press_enter=true) for URLs/searches, key_chord([\"ctrl\", \"t\"]) for a new tab, and key_chord([\"ctrl\", \"w\"]) to close a tab.\n\
If toolResponse returns status \"no_effect\" or includes nearest_elements, use nearest_elements coordinates/labels or a keyboard shortcut instead of repeating the exact same click. \
If toolResponse returns status \"blocked_elevated_window\", that window is running as Administrator and cannot be automated at standard privilege; do not keep retrying blocked actions on it — switch away or briefly explain the Administrator block.";

/// Harness lifecycle commands triggered by voice tool calls (`cancel_execution`, `close_harness`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessCommand {
    CancelExecution,
    CloseHarness,
}

/// Events emitted by a live or turn-based multimodal transport.
#[derive(Debug, Clone)]
pub enum TransportEvent {
    ToolCall {
        call_id: String,
        tool_name: String,
        action: Action,
        /// Additional batched function-call `(id, name)` pairs in the same `toolCall` message
        /// that must be acknowledged as skipped so single-step visual feedback stays atomic.
        extra_calls: Vec<(String, String)>,
    },
    HarnessControl {
        call_id: String,
        tool_name: String,
        command: HarnessCommand,
        reason: Option<String>,
        extra_calls: Vec<(String, String)>,
    },
    InputTranscript {
        text: String,
    },
    ModelText {
        text: String,
        is_transcription: bool,
    },
    TurnComplete,
    AudioSuppressed {
        bytes: usize,
    },
    Usage {
        image_tokens: u32,
        audio_tokens: u32,
        total_tokens: u32,
    },
    Closed {
        reason: String,
    },
}

/// Hint about nearby interactive UIA controls returned on `no_effect` clicks for self-healing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NearestElementHint {
    pub label: String,
    pub control_type: String,
    pub x_norm: i32,
    pub y_norm: i32,
}

/// Structured state returned atomically alongside the post-action screenshot in `toolResponse`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFeedback {
    pub call_id: String,
    pub tool_name: String,
    pub status: String,
    pub foreground_window: Option<String>,
    pub focused_control: Option<String>,
    pub screen_updated: bool,
    pub detail: String,
    #[serde(default)]
    pub nearest_elements: Vec<NearestElementHint>,
    #[serde(default)]
    pub extra_calls_to_ack: Vec<(String, String)>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unified backend interface behind which Gemini Live, Flash Lite, and OpenRouter sit.
/// Methods take `&self` so Phase 3's `tokio::select!` loop can concurrently stream video,
/// audio, VAD markers, and tool responses without `&mut self` borrow conflicts.
pub trait ModelTransport: Send + Sync {
    fn name(&self) -> &'static str;

    fn send_frame<'a>(&'a self, frame: &'a EncodedFrame) -> BoxFuture<'a, Result<()>>;

    fn send_audio_pcm16<'a>(&'a self, pcm_16khz: &'a [i16]) -> BoxFuture<'a, Result<()>>;

    fn send_activity_start(&self) -> BoxFuture<'_, Result<()>>;

    fn send_activity_end(&self) -> BoxFuture<'_, Result<()>>;

    fn send_tool_feedback<'a>(
        &'a self,
        feedback: &'a ToolFeedback,
        post_action_frame: Option<&'a EncodedFrame>,
    ) -> BoxFuture<'a, Result<()>>;

    fn close(&self) -> BoxFuture<'_, Result<()>>;
}

/// Active transport handle paired with its inbound event stream.
#[allow(dead_code)]
pub struct TransportSession {
    pub transport: Arc<dyn ModelTransport>,
    pub events: mpsc::Receiver<TransportEvent>,
}

/// Configuration for [`GeminiLiveTransport`].
#[derive(Clone)]
pub struct GeminiLiveConfig {
    pub api_key: String,
    pub model: String,
    pub ws_url_override: Option<String>,
    pub silent_act_mode: bool,
    pub enable_audio_transcription: bool,
    pub system_instruction: String,
    pub connect_timeout: Duration,
}

impl fmt::Debug for GeminiLiveConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiLiveConfig")
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field(
                "ws_url_override",
                &self.ws_url_override.as_deref().map(sanitize_url_for_log),
            )
            .field("silent_act_mode", &self.silent_act_mode)
            .field(
                "enable_audio_transcription",
                &self.enable_audio_transcription,
            )
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl Default for GeminiLiveConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: GEMINI_LIVE_DEFAULT_MODEL.to_string(),
            ws_url_override: None,
            silent_act_mode: true,
            enable_audio_transcription: true,
            system_instruction: DEFAULT_SYSTEM_INSTRUCTION.to_string(),
            connect_timeout: Duration::from_secs(10),
        }
    }
}

impl GeminiLiveConfig {
    #[allow(dead_code)]
    pub fn from_env_or_creds(silent_act_mode: bool) -> Result<Self> {
        let api_key = resolve_creds_api_key()?;
        Ok(Self {
            api_key,
            silent_act_mode,
            ..Self::default()
        })
    }

    fn resolved_ws_url(&self) -> Result<String> {
        if let Some(override_url) = &self.ws_url_override {
            let trimmed = override_url.trim();
            if trimmed.is_empty() {
                return Err(anyhow!("ws_url_override is empty"));
            }
            return Ok(trimmed.to_string());
        }
        let key = self.api_key.trim();
        if key.is_empty() {
            return Err(anyhow!("Gemini API key is required when ws_url_override is unset"));
        }
        Ok(format!("{GEMINI_LIVE_DEFAULT_WS_ENDPOINT}?key={key}"))
    }
}

enum WriterCmd {
    Text(String),
    Pong(Vec<u8>),
    Close(oneshot::Sender<()>),
}

/// Full-duplex `models/gemini-4-live` `BidiGenerateContent` WebSocket transport.
pub struct GeminiLiveTransport {
    config: GeminiLiveConfig,
    writer_tx: mpsc::Sender<WriterCmd>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
    sliding_window_active: bool,
    audio_transcription_active: bool,
    latest_total_tokens: Arc<AtomicU32>,
    connected_at: Instant,
}

impl fmt::Debug for GeminiLiveTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiLiveTransport")
            .field("config", &self.config)
            .field("sliding_window_active", &self.sliding_window_active)
            .field(
                "audio_transcription_active",
                &self.audio_transcription_active,
            )
            .field(
                "latest_total_tokens",
                &self.latest_total_tokens.load(Ordering::Relaxed),
            )
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl GeminiLiveTransport {
    /// Connect to `BidiGenerateContent`, negotiate `setup` (automatically falling back if
    /// `inputAudioTranscription`/`outputAudioTranscription` or `contextWindowCompression.slidingWindow`
    /// is rejected), and spawn full-duplex reader/writer tasks.
    pub async fn connect(
        config: GeminiLiveConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let ws_url = config.resolved_ws_url()?;
        let safe_url = sanitize_url_for_log(&ws_url).to_string();

        let mut attempts = Vec::with_capacity(3);
        attempts.push((true, config.enable_audio_transcription));
        if config.enable_audio_transcription {
            attempts.push((true, false));
        }
        attempts.push((false, false));

        let mut last_err: Option<anyhow::Error> = None;
        for (idx, &(try_sliding, try_transcription)) in attempts.iter().enumerate() {
            let has_more_attempts = idx + 1 < attempts.len();
            let mut ws_cfg = WebSocketConfig::default();
            ws_cfg.write_buffer_size = 0;

            let (mut ws_stream, _resp) = match tokio::time::timeout(
                config.connect_timeout,
                tokio_tungstenite::connect_async_with_config(&ws_url, Some(ws_cfg), true),
            )
            .await
            {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    let msg = redact_secret(&err.to_string(), &config.api_key);
                    return Err(anyhow!("WebSocket connect to {safe_url} failed: {msg}"));
                }
                Err(_) => {
                    return Err(anyhow!(
                        "WebSocket connect to {safe_url} timed out after {:?}",
                        config.connect_timeout
                    ));
                }
            };

            let setup_json =
                build_setup_payload(&config, try_sliding, try_transcription).to_string();
            if let Err(err) = ws_stream.send(Message::Text(setup_json)).await {
                let msg = redact_secret(&err.to_string(), &config.api_key);
                let _ = ws_stream.close(None).await;
                if has_more_attempts {
                    last_err = Some(anyhow!(
                        "setup send failed (slidingWindow={try_sliding}, transcription={try_transcription}): {msg}"
                    ));
                    continue;
                }
                return Err(anyhow!("setup send failed: {msg}"));
            }

            match await_setup_complete(&mut ws_stream, config.connect_timeout, &config.api_key).await
            {
                Ok(()) => {
                    let (mut sink, mut stream) = ws_stream.split();
                    let (writer_tx, mut writer_rx) = mpsc::channel::<WriterCmd>(128);
                    let (event_tx, event_rx) = mpsc::channel::<TransportEvent>(128);
                    let closed = Arc::new(AtomicBool::new(false));
                    let latest_total_tokens = Arc::new(AtomicU32::new(0));

                    let writer_closed = Arc::clone(&closed);
                    let writer_key = config.api_key.clone();
                    let writer_handle = tokio::spawn(async move {
                        while let Some(cmd) = writer_rx.recv().await {
                            match cmd {
                                WriterCmd::Text(txt) => {
                                    if let Err(err) = sink.send(Message::Text(txt)).await {
                                        let msg = redact_secret(&err.to_string(), &writer_key);
                                        warn!(error = %msg, "GeminiLiveTransport WebSocket write failed");
                                        writer_closed.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                                WriterCmd::Pong(payload) => {
                                    if let Err(err) = sink.send(Message::Pong(payload)).await {
                                        let msg = redact_secret(&err.to_string(), &writer_key);
                                        warn!(error = %msg, "GeminiLiveTransport WebSocket pong failed");
                                        writer_closed.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                                WriterCmd::Close(ack) => {
                                    let _ = sink.send(Message::Close(None)).await;
                                    let _ = sink.close().await;
                                    writer_closed.store(true, Ordering::Release);
                                    let _ = ack.send(());
                                    break;
                                }
                            }
                        }
                    });

                    let reader_closed = Arc::clone(&closed);
                    let reader_tokens = Arc::clone(&latest_total_tokens);
                    let reader_writer_tx = writer_tx.clone();
                    let silent_act = config.silent_act_mode;
                    let reader_key = config.api_key.clone();
                    let reader_handle = tokio::spawn(async move {
                        while let Some(item) = stream.next().await {
                            match item {
                                Ok(Message::Text(txt)) => {
                                    handle_server_json(
                                        txt.as_bytes(),
                                        silent_act,
                                        &reader_tokens,
                                        &event_tx,
                                    )
                                    .await;
                                }
                                Ok(Message::Binary(bin)) => {
                                    handle_server_json(
                                        &bin,
                                        silent_act,
                                        &reader_tokens,
                                        &event_tx,
                                    )
                                    .await;
                                }
                                Ok(Message::Ping(payload)) => {
                                    let _ = reader_writer_tx.try_send(WriterCmd::Pong(payload));
                                }
                                Ok(Message::Pong(_)) => {}
                                Ok(Message::Frame(_)) => {}
                                Ok(Message::Close(frame)) => {
                                    let reason = frame
                                        .map(|f| format!("code={} reason={}", f.code, f.reason))
                                        .unwrap_or_else(|| "remote closed".to_string());
                                    reader_closed.store(true, Ordering::Release);
                                    let _ = event_tx.send(TransportEvent::Closed { reason }).await;
                                    return;
                                }
                                Err(err) => {
                                    let msg = redact_secret(&err.to_string(), &reader_key);
                                    reader_closed.store(true, Ordering::Release);
                                    let _ = event_tx
                                        .send(TransportEvent::Closed {
                                            reason: format!("ws error: {msg}"),
                                        })
                                        .await;
                                    return;
                                }
                            }
                        }
                        if !reader_closed.swap(true, Ordering::AcqRel) {
                            let _ = event_tx
                                .send(TransportEvent::Closed {
                                    reason: "stream ended".to_string(),
                                })
                                .await;
                        }
                    });

                    info!(
                        endpoint = %safe_url,
                        model = %config.model,
                        sliding_window = try_sliding,
                        audio_transcription = try_transcription,
                        silent_act_mode = config.silent_act_mode,
                        "GeminiLiveTransport connected and setupComplete received"
                    );

                    return Ok((
                        Self {
                            config,
                            writer_tx,
                            reader_handle: Mutex::new(Some(reader_handle)),
                            writer_handle: Mutex::new(Some(writer_handle)),
                            closed,
                            sliding_window_active: try_sliding,
                            audio_transcription_active: try_transcription,
                            latest_total_tokens,
                            connected_at: Instant::now(),
                        },
                        event_rx,
                    ));
                }
                Err(err) => {
                    let _ = ws_stream.close(None).await;
                    if has_more_attempts {
                        warn!(
                            error = %err,
                            sliding_window = try_sliding,
                            audio_transcription = try_transcription,
                            "GeminiLiveTransport setup failed; retrying fallback setup flags"
                        );
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("GeminiLiveTransport setup failed")))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn sliding_window_active(&self) -> bool {
        self.sliding_window_active
    }

    #[allow(dead_code)]
    pub fn audio_transcription_active(&self) -> bool {
        self.audio_transcription_active
    }

    pub fn latest_total_tokens(&self) -> u32 {
        self.latest_total_tokens.load(Ordering::Relaxed)
    }

    pub fn age(&self) -> Duration {
        self.connected_at.elapsed()
    }

    async fn send_json_text(&self, payload: Value) -> Result<()> {
        if self.is_closed() {
            return Err(anyhow!("GeminiLiveTransport is closed"));
        }
        self.writer_tx
            .send(WriterCmd::Text(payload.to_string()))
            .await
            .map_err(|_| anyhow!("GeminiLiveTransport writer channel closed"))
    }
}

impl Drop for GeminiLiveTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut guard) = self.reader_handle.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
        if let Ok(mut guard) = self.writer_handle.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

impl ModelTransport for GeminiLiveTransport {
    fn name(&self) -> &'static str {
        "gemini-4-live"
    }

    fn send_frame<'a>(&'a self, frame: &'a EncodedFrame) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let b64 = encode_base64(&frame.bytes);
            self.send_json_text(json!({
                "realtimeInput": {
                    "video": {
                        "mimeType": frame.format.mime_type(),
                        "data": b64,
                    }
                }
            }))
            .await
        })
    }

    fn send_audio_pcm16<'a>(&'a self, pcm_16khz: &'a [i16]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut le_bytes = Vec::with_capacity(pcm_16khz.len() * 2);
            for &s in pcm_16khz {
                le_bytes.extend_from_slice(&s.to_le_bytes());
            }
            let b64 = encode_base64(&le_bytes);
            self.send_json_text(json!({
                "realtimeInput": {
                    "audio": {
                        "mimeType": "audio/pcm;rate=16000",
                        "data": b64,
                    }
                }
            }))
            .await
        })
    }

    fn send_activity_start(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.send_json_text(json!({
                "realtimeInput": { "activityStart": {} }
            }))
            .await
        })
    }

    fn send_activity_end(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.send_json_text(json!({
                "realtimeInput": { "activityEnd": {} }
            }))
            .await
        })
    }

    fn send_tool_feedback<'a>(
        &'a self,
        feedback: &'a ToolFeedback,
        post_action_frame: Option<&'a EncodedFrame>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let payload = build_tool_response_payload(feedback, post_action_frame);
            self.send_json_text(payload).await
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Release);
            let (ack_tx, ack_rx) = oneshot::channel();
            if self.writer_tx.send(WriterCmd::Close(ack_tx)).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_millis(500), ack_rx).await;
            }
            if let Ok(mut guard) = self.reader_handle.lock() {
                if let Some(h) = guard.take() {
                    h.abort();
                }
            }
            Ok(())
        })
    }
}

/// Dual-socket warm-handover wrapper around [`GeminiLiveTransport`].
/// When session age or token count exceeds configured thresholds during idle windows,
/// connects Socket B in the background, primes it with the latest frame + optional summary,
/// atomically swaps via `ArcSwap`, and closes Socket A with zero dead-air interruption.
pub struct WarmHandoverTransport {
    config: GeminiLiveConfig,
    active: ArcSwap<GeminiLiveTransport>,
    event_tx: mpsc::Sender<TransportEvent>,
    active_suppress_closed: Mutex<Arc<AtomicBool>>,
    active_forwarder: Mutex<Option<JoinHandle<()>>>,
    latest_tokens: Arc<AtomicU32>,
    started_at: Mutex<Instant>,
    max_session_age: Duration,
    max_session_tokens: u32,
    latest_frame: Mutex<Option<EncodedFrame>>,
    rotate_lock: tokio::sync::Mutex<()>,
}

impl fmt::Debug for WarmHandoverTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WarmHandoverTransport")
            .field("config", &self.config)
            .field("max_session_age", &self.max_session_age)
            .field("max_session_tokens", &self.max_session_tokens)
            .field(
                "latest_tokens",
                &self.latest_tokens.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl WarmHandoverTransport {
    pub async fn connect(
        config: GeminiLiveConfig,
        max_session_age: Duration,
        max_session_tokens: u32,
    ) -> Result<(Arc<Self>, mpsc::Receiver<TransportEvent>)> {
        let (transport, rx) = GeminiLiveTransport::connect(config.clone()).await?;
        let (event_tx, event_rx) = mpsc::channel::<TransportEvent>(128);
        let latest_tokens = Arc::new(AtomicU32::new(0));
        let suppress_closed = Arc::new(AtomicBool::new(false));

        let forwarder = spawn_event_forwarder(
            rx,
            event_tx.clone(),
            Arc::clone(&latest_tokens),
            Arc::clone(&suppress_closed),
        );

        let wrapper = Arc::new(Self {
            config,
            active: ArcSwap::from_pointee(transport),
            event_tx,
            active_suppress_closed: Mutex::new(suppress_closed),
            active_forwarder: Mutex::new(Some(forwarder)),
            latest_tokens,
            started_at: Mutex::new(Instant::now()),
            max_session_age,
            max_session_tokens,
            latest_frame: Mutex::new(None),
            rotate_lock: tokio::sync::Mutex::new(()),
        });

        Ok((wrapper, event_rx))
    }

    #[allow(dead_code)]
    pub fn active_age(&self) -> Duration {
        self.started_at
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_else(|_| self.active.load().age())
    }

    #[allow(dead_code)]
    pub fn active_tokens(&self) -> u32 {
        self.latest_tokens
            .load(Ordering::Relaxed)
            .max(self.active.load().latest_total_tokens())
    }

    /// Pre-warm Socket B while VAD and tool execution are idle whenever session age or token
    /// budget exceeds threshold, atomically swap via `ArcSwap`, and retire Socket A cleanly.
    pub async fn maybe_rotate_while_idle(&self, state_summary: Option<&str>) -> Result<bool> {
        let _guard = self.rotate_lock.lock().await;
        let cur = self.active.load_full();
        let age = self
            .started_at
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_else(|_| cur.age());
        let tokens = self
            .latest_tokens
            .load(Ordering::Relaxed)
            .max(cur.latest_total_tokens());

        if age < self.max_session_age && tokens < self.max_session_tokens {
            return Ok(false);
        }

        let mut next_cfg = self.config.clone();
        if let Some(summary) = state_summary.map(str::trim).filter(|s| !s.is_empty()) {
            next_cfg.system_instruction = format!(
                "{}\n\nSession handover summary:\n{summary}",
                next_cfg.system_instruction
            );
        }

        let (sock_b, rx_b) = GeminiLiveTransport::connect(next_cfg).await?;
        if let Some(frame) = self.latest_frame.lock().ok().and_then(|g| g.clone()) {
            sock_b.send_frame(&frame).await?;
        }

        let new_suppress = Arc::new(AtomicBool::new(false));
        let new_forwarder = spawn_event_forwarder(
            rx_b,
            self.event_tx.clone(),
            Arc::clone(&self.latest_tokens),
            Arc::clone(&new_suppress),
        );

        // Suppress Socket A's close event before swapping and closing Socket A.
        if let Ok(mut sup_guard) = self.active_suppress_closed.lock() {
            sup_guard.store(true, Ordering::Release);
            *sup_guard = new_suppress;
        }
        let prev_forwarder = self
            .active_forwarder
            .lock()
            .ok()
            .and_then(|mut g| g.replace(new_forwarder));

        self.latest_tokens.store(0, Ordering::Relaxed);
        if let Ok(mut ts) = self.started_at.lock() {
            *ts = Instant::now();
        }

        let old = self.active.swap(Arc::new(sock_b));
        let _ = old.close().await;
        if let Some(h) = prev_forwarder {
            // Let the forwarder drain/exit quietly rather than racing if Socket A already sent Close.
            drop(h);
        }

        info!(
            prev_age_ms = age.as_secs_f64() * 1000.0,
            prev_tokens = tokens,
            "WarmHandoverTransport rotated active Gemini Live socket cleanly"
        );
        Ok(true)
    }
}

impl Drop for WarmHandoverTransport {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active_forwarder.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

impl ModelTransport for WarmHandoverTransport {
    fn name(&self) -> &'static str {
        "gemini-4-live-warm-handover"
    }

    fn send_frame<'a>(&'a self, frame: &'a EncodedFrame) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Ok(mut g) = self.latest_frame.lock() {
                *g = Some(frame.clone());
            }
            let cur = self.active.load_full();
            cur.send_frame(frame).await
        })
    }

    fn send_audio_pcm16<'a>(&'a self, pcm_16khz: &'a [i16]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let cur = self.active.load_full();
            cur.send_audio_pcm16(pcm_16khz).await
        })
    }

    fn send_activity_start(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let cur = self.active.load_full();
            cur.send_activity_start().await
        })
    }

    fn send_activity_end(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let cur = self.active.load_full();
            cur.send_activity_end().await
        })
    }

    fn send_tool_feedback<'a>(
        &'a self,
        feedback: &'a ToolFeedback,
        post_action_frame: Option<&'a EncodedFrame>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(frame) = post_action_frame {
                if let Ok(mut g) = self.latest_frame.lock() {
                    *g = Some(frame.clone());
                }
            }
            let cur = self.active.load_full();
            cur.send_tool_feedback(feedback, post_action_frame).await
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Ok(sup) = self.active_suppress_closed.lock() {
                sup.store(true, Ordering::Release);
            }
            let cur = self.active.load_full();
            cur.close().await
        })
    }
}

fn spawn_event_forwarder(
    mut rx: mpsc::Receiver<TransportEvent>,
    tx: mpsc::Sender<TransportEvent>,
    latest_tokens: Arc<AtomicU32>,
    suppress_closed: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let TransportEvent::Usage { total_tokens, .. } = &ev {
                latest_tokens.store(*total_tokens, Ordering::Relaxed);
            }
            if matches!(ev, TransportEvent::Closed { .. })
                && suppress_closed.load(Ordering::Acquire)
            {
                break;
            }
            if tx.send(ev).await.is_err() {
                break;
            }
        }
    })
}

/// Secondary single-turn HTTPS fallback transport using `gemini-3.5-flash-lite` via `reqwest`.
#[allow(dead_code)]
pub struct GeminiFlashLiteTransport {
    client: reqwest::Client,
    api_key: String,
    endpoint_url: String,
    event_tx: mpsc::Sender<TransportEvent>,
    latest_frame: Mutex<Option<EncodedFrame>>,
    buffered_audio_bytes: Mutex<Vec<u8>>,
    pending_prompt: Mutex<String>,
}

impl fmt::Debug for GeminiFlashLiteTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiFlashLiteTransport")
            .field("endpoint_url", &sanitize_url_for_log(&self.endpoint_url))
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

#[allow(dead_code)]
impl GeminiFlashLiteTransport {
    pub fn with_api_key(
        api_key: impl Into<String>,
        endpoint_url: Option<String>,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            return Err(anyhow!("Gemini API key is empty"));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("build reqwest client for GeminiFlashLiteTransport")?;
        let (event_tx, event_rx) = mpsc::channel(32);
        Ok((
            Self {
                client,
                api_key: key,
                endpoint_url: endpoint_url.unwrap_or_else(|| GEMINI_FLASH_LITE_ENDPOINT.to_string()),
                event_tx,
                latest_frame: Mutex::new(None),
                buffered_audio_bytes: Mutex::new(Vec::new()),
                pending_prompt: Mutex::new(
                    "Inspect the desktop frame and return the single best next tool call."
                        .to_string(),
                ),
            },
            event_rx,
        ))
    }

    pub fn from_env_or_creds() -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let key = resolve_creds_api_key()?;
        Self::with_api_key(key, None)
    }

    pub fn set_prompt(&self, prompt: impl Into<String>) {
        if let Ok(mut p) = self.pending_prompt.lock() {
            *p = prompt.into();
        }
    }

    /// Evaluate a single desktop frame and text/audio prompt synchronously against `generateContent`.
    pub async fn evaluate_turn(&self, frame: &EncodedFrame, instruction: &str) -> Result<Option<Action>> {
        let payload = json!({
            "contents": [{
                "parts": [
                    {
                        "inlineData": {
                            "mimeType": frame.format.mime_type(),
                            "data": encode_base64(&frame.bytes),
                        }
                    },
                    { "text": instruction }
                ]
            }],
            "tools": [{ "functionDeclarations": desktop_function_declarations() }],
            "generationConfig": {
                "temperature": 0.0,
                "thinkingConfig": { "thinkingLevel": "minimal" }
            }
        });

        let resp = self
            .client
            .post(&self.endpoint_url)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|err| anyhow!("Flash Lite request failed: {}", err.without_url()))?;

        let status = resp.status();
        let body = resp.text().await.context("read Flash Lite response")?;
        if !status.is_success() {
            return Err(anyhow!("Flash Lite HTTP {status}: {body}"));
        }

        let root: Value = serde_json::from_str(&body).context("parse Flash Lite response JSON")?;
        let parts = root
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
            .ok_or_else(|| anyhow!("Flash Lite response missing candidates[0].content.parts"))?;

        for part in parts {
            if let Some(fc) = part.get("functionCall") {
                let (_, _, action) = parse_function_call(fc)?;
                return Ok(Some(action));
            }
        }
        Ok(None)
    }
}

impl ModelTransport for GeminiFlashLiteTransport {
    fn name(&self) -> &'static str {
        "gemini-3.5-flash-lite"
    }

    fn send_frame<'a>(&'a self, frame: &'a EncodedFrame) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Ok(mut g) = self.latest_frame.lock() {
                *g = Some(frame.clone());
            }
            Ok(())
        })
    }

    fn send_audio_pcm16<'a>(&'a self, pcm_16khz: &'a [i16]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Ok(mut g) = self.buffered_audio_bytes.lock() {
                for &s in pcm_16khz {
                    g.extend_from_slice(&s.to_le_bytes());
                }
            }
            Ok(())
        })
    }

    fn send_activity_start(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Ok(mut g) = self.buffered_audio_bytes.lock() {
                g.clear();
            }
            Ok(())
        })
    }

    fn send_activity_end(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let frame = self
                .latest_frame
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .ok_or_else(|| anyhow!("GeminiFlashLiteTransport has no frame buffered"))?;
            let prompt = self
                .pending_prompt
                .lock()
                .map(|p| p.clone())
                .unwrap_or_default();
            if let Some(action) = self.evaluate_turn(&frame, &prompt).await? {
                let _ = self
                    .event_tx
                    .send(TransportEvent::ToolCall {
                        call_id: "flash_lite_0".to_string(),
                        tool_name: action_tool_name(&action).to_string(),
                        action,
                        extra_calls: Vec::new(),
                    })
                    .await;
            }
            let _ = self.event_tx.send(TransportEvent::TurnComplete).await;
            Ok(())
        })
    }

    fn send_tool_feedback<'a>(
        &'a self,
        _feedback: &'a ToolFeedback,
        post_action_frame: Option<&'a EncodedFrame>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(frame) = post_action_frame {
                if let Ok(mut g) = self.latest_frame.lock() {
                    *g = Some(frame.clone());
                }
            }
            let _ = self.event_tx.send(TransportEvent::TurnComplete).await;
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let _ = self
                .event_tx
                .send(TransportEvent::Closed {
                    reason: "closed by client".to_string(),
                })
                .await;
            Ok(())
        })
    }
}

#[allow(dead_code)]
fn action_tool_name(action: &Action) -> &'static str {
    match action {
        Action::Click { .. } => "click",
        Action::TypeText { .. } => "type_text",
        Action::KeyChord { .. } => "key_chord",
        Action::Scroll { .. } => "scroll",
        Action::Move { .. } => "move_cursor",
    }
}

async fn await_setup_complete<S>(
    ws_stream: &mut tokio_tungstenite::WebSocketStream<S>,
    timeout: Duration,
    api_key: &str,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(timeout, async {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(Message::Text(txt)) => {
                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                        if val.get("setupComplete").is_some() {
                            return Ok(());
                        }
                    }
                }
                Ok(Message::Binary(bin)) => {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bin) {
                        if val.get("setupComplete").is_some() {
                            return Ok(());
                        }
                    }
                }
                Ok(Message::Ping(p)) => {
                    let _ = ws_stream.send(Message::Pong(p)).await;
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                Ok(Message::Close(frame)) => {
                    let reason = frame
                        .map(|f| format!("code={} reason={}", f.code, f.reason))
                        .unwrap_or_else(|| "server closed before setupComplete".to_string());
                    return Err(anyhow!("WebSocket closed during setup: {reason}"));
                }
                Err(err) => {
                    let msg = redact_secret(&err.to_string(), api_key);
                    return Err(anyhow!("WebSocket error during setup: {msg}"));
                }
            }
        }
        Err(anyhow!("WebSocket stream ended before setupComplete"))
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting {timeout:?} for setupComplete"))?
}

fn redact_secret(text: &str, secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    text.replace(trimmed, "[REDACTED]")
}

fn desktop_function_declarations() -> Vec<Value> {
    vec![
        json!({
            "name": "click",
            "description": "Click a visible desktop UI control using normalized [0..1000] coordinates across the captured monitor.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "x": {
                        "type": "NUMBER",
                        "description": "Normalized horizontal coordinate from 0 (left) to 1000 (right)."
                    },
                    "y": {
                        "type": "NUMBER",
                        "description": "Normalized vertical coordinate from 0 (top) to 1000 (bottom)."
                    },
                    "target_label": {
                        "type": "STRING",
                        "description": "Exact visible label text of the target UI control."
                    },
                    "control_type": {
                        "type": "STRING",
                        "description": "UI Automation control type such as Button, Edit, MenuItem, TabItem, Hyperlink, CheckBox."
                    },
                    "button": {
                        "type": "STRING",
                        "enum": ["left", "right", "middle"],
                        "description": "Optional mouse button (defaults to left)."
                    },
                    "double_click": {
                        "type": "BOOLEAN",
                        "description": "Optional true for double-click (defaults to false)."
                    }
                },
                "required": ["x", "y", "target_label", "control_type"]
            }
        }),
        json!({
            "name": "type_text",
            "description": "Type text into the currently focused desktop input control.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "text": {
                        "type": "STRING",
                        "description": "Exact text string to type."
                    },
                    "press_enter": {
                        "type": "BOOLEAN",
                        "description": "Whether to press Enter after typing (defaults to false)."
                    }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "key_chord",
            "description": "Send a keyboard shortcut or key chord such as [\"ctrl\", \"c\"] or [\"enter\"].",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "keys": {
                        "type": "ARRAY",
                        "items": { "type": "STRING" },
                        "description": "Ordered key names to press together."
                    }
                },
                "required": ["keys"]
            }
        }),
        json!({
            "name": "scroll",
            "description": "Scroll vertically at normalized [0..1000] screen coordinates.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "x": {
                        "type": "NUMBER",
                        "description": "Normalized horizontal coordinate [0..1000]."
                    },
                    "y": {
                        "type": "NUMBER",
                        "description": "Normalized vertical coordinate [0..1000]."
                    },
                    "delta_y": {
                        "type": "INTEGER",
                        "description": "Vertical scroll amount (positive=up, negative=down; 1..20 counts as wheel notches)."
                    }
                },
                "required": ["x", "y", "delta_y"]
            }
        }),
        json!({
            "name": "move_cursor",
            "description": "Move the mouse cursor to normalized [0..1000] screen coordinates without clicking.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "x": {
                        "type": "NUMBER",
                        "description": "Normalized horizontal coordinate [0..1000]."
                    },
                    "y": {
                        "type": "NUMBER",
                        "description": "Normalized vertical coordinate [0..1000]."
                    }
                },
                "required": ["x", "y"]
            }
        }),
        json!({
            "name": "cancel_execution",
            "description": "Immediately cancel or stop the current automation task and return Glide to idle when the user says stop, cancel, abort, hold on, or never mind.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "reason": {
                        "type": "STRING",
                        "description": "Optional brief reason for cancelling."
                    }
                }
            }
        }),
        json!({
            "name": "close_harness",
            "description": "Cleanly close and exit the Glide harness application when the user says bye, goodbye, close, close yourself, quit, exit, or shut down.",
            "parameters": {
                "type": "OBJECT",
                "properties": {
                    "reason": {
                        "type": "STRING",
                        "description": "Optional brief farewell or reason for closing."
                    }
                }
            }
        }),
    ]
}

fn build_setup_payload(
    config: &GeminiLiveConfig,
    enable_sliding_window: bool,
    enable_transcription: bool,
) -> Value {
    let mut setup = json!({
        "model": config.model,
        "generationConfig": {
            "responseModalities": ["AUDIO"]
        },
        "realtimeInputConfig": {
            "automaticActivityDetection": {
                "disabled": true
            }
        },
        "systemInstruction": {
            "parts": [{ "text": config.system_instruction }]
        },
        "tools": [{
            "functionDeclarations": desktop_function_declarations()
        }]
    });

    if enable_sliding_window {
        setup["contextWindowCompression"] = json!({ "slidingWindow": {} });
    }
    if enable_transcription {
        setup["inputAudioTranscription"] = json!({});
        setup["outputAudioTranscription"] = json!({});
    }
    json!({ "setup": setup })
}

fn build_tool_response_payload(
    feedback: &ToolFeedback,
    post_action_frame: Option<&EncodedFrame>,
) -> Value {
    let mut resp_obj = json!({
        "status": feedback.status,
        "foreground_window": feedback.foreground_window,
        "focused_control": feedback.focused_control,
        "screen_updated": feedback.screen_updated,
        "detail": feedback.detail,
    });
    if !feedback.nearest_elements.is_empty() {
        resp_obj["nearest_elements"] = json!(feedback.nearest_elements);
    }

    let mut primary = json!({
        "id": feedback.call_id,
        "name": feedback.tool_name,
        "response": resp_obj,
    });

    if let Some(frame) = post_action_frame {
        primary["parts"] = json!([{
            "inlineData": {
                "mimeType": frame.format.mime_type(),
                "data": encode_base64(&frame.bytes),
            }
        }]);
    }

    let mut function_responses = Vec::with_capacity(1 + feedback.extra_calls_to_ack.len());
    function_responses.push(primary);
    for (extra_id, extra_name) in &feedback.extra_calls_to_ack {
        function_responses.push(json!({
            "id": extra_id,
            "name": extra_name,
            "response": {
                "status": "skipped_wait_for_updated_screen"
            }
        }));
    }

    json!({
        "toolResponse": {
            "functionResponses": function_responses
        }
    })
}

async fn handle_server_json(
    raw: &[u8],
    silent_act_mode: bool,
    latest_total_tokens: &AtomicU32,
    event_tx: &mpsc::Sender<TransportEvent>,
) {
    let val: Value = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(err) => {
            debug!(error = %err, bytes = raw.len(), "Ignoring non-JSON server WebSocket payload");
            return;
        }
    };

    if let Some(usage) = val.get("usageMetadata") {
        let (image_tokens, audio_tokens, total_tokens) = parse_usage_metadata(usage);
        latest_total_tokens.store(total_tokens, Ordering::Relaxed);
        let _ = event_tx
            .send(TransportEvent::Usage {
                image_tokens,
                audio_tokens,
                total_tokens,
            })
            .await;
    }

    if let Some(sc) = val.get("serverContent") {
        if let Some(txt) = sc
            .get("inputTranscription")
            .and_then(|t| t.get("text"))
            .and_then(|v| v.as_str())
        {
            if !txt.is_empty() {
                let _ = event_tx
                    .send(TransportEvent::InputTranscript {
                        text: txt.to_string(),
                    })
                    .await;
            }
        }
        if let Some(txt) = sc
            .get("outputTranscription")
            .and_then(|t| t.get("text"))
            .and_then(|v| v.as_str())
        {
            if !txt.is_empty() {
                let _ = event_tx
                    .send(TransportEvent::ModelText {
                        text: txt.to_string(),
                        is_transcription: true,
                    })
                    .await;
            }
        }
        if let Some(parts) = sc
            .get("modelTurn")
            .and_then(|mt| mt.get("parts"))
            .and_then(|p| p.as_array())
        {
            for part in parts {
                if let Some(txt) = part.get("text").and_then(|t| t.as_str()) {
                    if !txt.trim().is_empty() {
                        if part.get("thought").and_then(|v| v.as_bool()) == Some(true) {
                            debug!(thought = %txt.trim(), "Model thought part");
                        } else {
                            let _ = event_tx
                                .send(TransportEvent::ModelText {
                                    text: txt.to_string(),
                                    is_transcription: false,
                                })
                                .await;
                        }
                    }
                }
                if let Some(inline) = part.get("inlineData") {
                    let mime = inline
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("audio/pcm");
                    if mime.starts_with("audio/") {
                        if let Some(data_b64) = inline.get("data").and_then(|d| d.as_str()) {
                            let decoded_len = match decode_base64(data_b64) {
                                Ok(bytes) => bytes.len(),
                                Err(_) => (data_b64.len() * 3) / 4,
                            };
                            if silent_act_mode && decoded_len > 0 {
                                let _ = event_tx
                                    .send(TransportEvent::AudioSuppressed { bytes: decoded_len })
                                    .await;
                            }
                        }
                    }
                }
            }
        }
        if sc.get("turnComplete").and_then(|v| v.as_bool()) == Some(true) {
            let _ = event_tx.send(TransportEvent::TurnComplete).await;
        }
    }

    if let Some(tc) = val.get("toolCall") {
        if let Some(fcs) = tc.get("functionCalls").and_then(|f| f.as_array()) {
            if let Some(first) = fcs.first() {
                let extra_calls: Vec<(String, String)> = fcs
                    .iter()
                    .skip(1)
                    .map(|fc| {
                        let id = fc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let name = fc
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        (id, name)
                    })
                    .collect();

                if let Some((call_id, tool_name, command, reason)) = parse_harness_control(first) {
                    let _ = event_tx
                        .send(TransportEvent::HarnessControl {
                            call_id,
                            tool_name,
                            command,
                            reason,
                            extra_calls,
                        })
                        .await;
                    return;
                }

                match parse_function_call(first) {
                    Ok((call_id, tool_name, action)) => {
                        let _ = event_tx
                            .send(TransportEvent::ToolCall {
                                call_id,
                                tool_name,
                                action,
                                extra_calls,
                            })
                            .await;
                    }
                    Err(err) => {
                        warn!(error = %err, "Failed to parse Gemini Live toolCall");
                    }
                }
            }
        }
    }
}

fn parse_harness_control(fc: &Value) -> Option<(String, String, HarnessCommand, Option<String>)> {
    let name = fc.get("name").and_then(|v| v.as_str())?;
    let command = match name {
        "cancel_execution" => HarnessCommand::CancelExecution,
        "close_harness" => HarnessCommand::CloseHarness,
        _ => return None,
    };
    let call_id = fc
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let reason = fc
        .get("args")
        .and_then(|a| a.get("reason"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Some((call_id, name.to_string(), command, reason))
}

fn parse_usage_metadata(usage: &Value) -> (u32, u32, u32) {
    let mut image_tokens = 0u32;
    let mut audio_tokens = 0u32;

    for list_key in ["promptTokensDetails", "responseTokensDetails"] {
        if let Some(items) = usage.get(list_key).and_then(|v| v.as_array()) {
            for item in items {
                let count = item
                    .get("tokenCount")
                    .and_then(|c| c.as_u64())
                    .unwrap_or(0) as u32;
                match item.get("modality").and_then(|m| m.as_str()) {
                    Some("IMAGE") => image_tokens = image_tokens.saturating_add(count),
                    Some("AUDIO") => audio_tokens = audio_tokens.saturating_add(count),
                    _ => {}
                }
            }
        }
    }

    let total_tokens = usage
        .get("totalTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    (image_tokens, audio_tokens, total_tokens)
}

fn json_f32(args: &Value, key: &str) -> Option<f32> {
    let v = args.get(key)?;
    if let Some(n) = v.as_f64() {
        return Some(n as f32);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<f32>().ok();
    }
    None
}

fn json_i32(args: &Value, key: &str) -> Option<i32> {
    let v = args.get(key)?;
    if let Some(n) = v.as_i64() {
        return Some(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32);
    }
    if let Some(n) = v.as_f64() {
        return Some(n.round() as i32);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<f64>().ok().map(|n| n.round() as i32);
    }
    None
}

fn parse_function_call(fc: &Value) -> Result<(String, String, Action)> {
    let call_id = fc
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let name = fc
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("functionCall missing name"))?
        .to_string();
    let args = fc.get("args").unwrap_or(&Value::Null);

    let action = match name.as_str() {
        "click" => {
            let x = json_f32(args, "x").ok_or_else(|| anyhow!("click missing numeric 'x'"))?;
            let y = json_f32(args, "y").ok_or_else(|| anyhow!("click missing numeric 'y'"))?;
            let target_label = args
                .get("target_label")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let control_type = args
                .get("control_type")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let button = match args
                .get("button")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            let double_click = args
                .get("double_click")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Action::Click {
                x,
                y,
                target_label,
                control_type,
                button,
                double_click,
            }
        }
        "type_text" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("type_text missing 'text'"))?
                .to_string();
            let press_enter = args
                .get("press_enter")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Action::TypeText { text, press_enter }
        }
        "key_chord" => {
            let keys = if let Some(arr) = args.get("keys").and_then(|v| v.as_array()) {
                arr.iter()
                    .filter_map(|k| k.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            } else if let Some(s) = args.get("keys").and_then(|v| v.as_str()) {
                s.split('+')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            } else {
                return Err(anyhow!("key_chord missing 'keys' array"));
            };
            Action::KeyChord { keys }
        }
        "scroll" => {
            let x = json_f32(args, "x").ok_or_else(|| anyhow!("scroll missing numeric 'x'"))?;
            let y = json_f32(args, "y").ok_or_else(|| anyhow!("scroll missing numeric 'y'"))?;
            let delta_y =
                json_i32(args, "delta_y").ok_or_else(|| anyhow!("scroll missing numeric 'delta_y'"))?;
            Action::Scroll { x, y, delta_y }
        }
        "move_cursor" => {
            let x =
                json_f32(args, "x").ok_or_else(|| anyhow!("move_cursor missing numeric 'x'"))?;
            let y =
                json_f32(args, "y").ok_or_else(|| anyhow!("move_cursor missing numeric 'y'"))?;
            Action::Move { x, y }
        }
        other => return Err(anyhow!("unknown functionCall tool '{other}'")),
    };

    Ok((call_id, name, action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ImageFormat, RectPx};
    use tokio::net::TcpListener;

    fn sample_png_frame() -> EncodedFrame {
        EncodedFrame {
            format: ImageFormat::Png,
            width: 1280,
            height: 720,
            source_bounds: RectPx {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4],
            resize_ms: 4.0,
            encode_ms: 5.0,
        }
    }

    async fn read_ws_json<S>(
        ws: &mut tokio_tungstenite::WebSocketStream<S>,
    ) -> Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            let msg = ws
                .next()
                .await
                .expect("client ws open")
                .expect("valid ws frame");
            match msg {
                Message::Text(t) => return serde_json::from_str(&t).expect("valid json"),
                Message::Binary(b) => return serde_json::from_slice(&b).expect("valid json"),
                Message::Ping(_) | Message::Pong(_) => continue,
                other => panic!("unexpected client frame: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn gemini_live_transport_full_closed_loop_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");

        let frame_for_assert = sample_png_frame();
        let pcm_samples: Vec<i16> = (0..640).map(|i| ((i % 100) as i16) * 200 - 10_000).collect();
        let pcm_for_assert = pcm_samples.clone();

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("accept ws handshake");

            // 1. Verify setup payload
            let setup_msg = read_ws_json(&mut ws).await;
            let setup = &setup_msg["setup"];
            assert_eq!(setup["model"], GEMINI_LIVE_DEFAULT_MODEL);
            assert_eq!(setup["generationConfig"]["responseModalities"], json!(["AUDIO"]));
            assert_eq!(
                setup["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
                json!(true)
            );
            assert!(setup["contextWindowCompression"]["slidingWindow"].is_object());
            let decls = setup["tools"][0]["functionDeclarations"]
                .as_array()
                .expect("functionDeclarations array");
            let names: Vec<&str> = decls
                .iter()
                .filter_map(|d| d["name"].as_str())
                .collect();
            assert_eq!(
                names,
                vec![
                    "click",
                    "type_text",
                    "key_chord",
                    "scroll",
                    "move_cursor",
                    "cancel_execution",
                    "close_harness"
                ]
            );

            // Send setupComplete as Message::Binary (just like Google BidiGenerateContent!)
            ws.send(Message::Binary(br#"{"setupComplete":{}}"#.to_vec()))
                .await
                .expect("send setupComplete");

            // 2. Verify frame + activityStart + PCM16 + activityEnd
            let video_msg = read_ws_json(&mut ws).await;
            assert_eq!(video_msg["realtimeInput"]["video"]["mimeType"], "image/png");
            let got_png = decode_base64(
                video_msg["realtimeInput"]["video"]["data"]
                    .as_str()
                    .expect("video b64"),
            )
            .expect("decode video b64");
            assert_eq!(got_png, frame_for_assert.bytes);

            let act_start = read_ws_json(&mut ws).await;
            assert!(act_start["realtimeInput"]["activityStart"].is_object());

            let audio_msg = read_ws_json(&mut ws).await;
            assert_eq!(
                audio_msg["realtimeInput"]["audio"]["mimeType"],
                "audio/pcm;rate=16000"
            );
            let got_audio = decode_base64(
                audio_msg["realtimeInput"]["audio"]["data"]
                    .as_str()
                    .expect("audio b64"),
            )
            .expect("decode audio b64");
            let mut expected_le = Vec::with_capacity(pcm_for_assert.len() * 2);
            for s in &pcm_for_assert {
                expected_le.extend_from_slice(&s.to_le_bytes());
            }
            assert_eq!(got_audio, expected_le);

            let act_end = read_ws_json(&mut ws).await;
            assert!(act_end["realtimeInput"]["activityEnd"].is_object());

            // 3. Server sends usage + outbound audio (which client must drop in Silent Act Mode) + toolCall
            let outbound_audio_b64 = encode_base64(&[10, 20, 30, 40, 50, 60]);
            let audio_srv = json!({
                "usageMetadata": {
                    "totalTokenCount": 313,
                    "promptTokensDetails": [
                        { "modality": "IMAGE", "tokenCount": 264 },
                        { "modality": "AUDIO", "tokenCount": 49 }
                    ]
                },
                "serverContent": {
                    "modelTurn": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/pcm;rate=24000",
                                "data": outbound_audio_b64
                            }
                        }]
                    }
                }
            });
            ws.send(Message::Binary(audio_srv.to_string().into_bytes()))
                .await
                .expect("send server audio");

            let tool_call = json!({
                "toolCall": {
                    "functionCalls": [{
                        "id": "call_1",
                        "name": "click",
                        "args": {
                            "x": 470,
                            "y": 382.5,
                            "target_label": "Run Diagnostics",
                            "control_type": "Button"
                        }
                    }]
                }
            });
            ws.send(Message::Binary(tool_call.to_string().into_bytes()))
                .await
                .expect("send toolCall");

            // 4. Receive atomic multimodal toolResponse and emit turnComplete
            let resp_msg = read_ws_json(&mut ws).await;
            let fr0 = &resp_msg["toolResponse"]["functionResponses"][0];
            assert_eq!(fr0["id"], "call_1");
            assert_eq!(fr0["name"], "click");
            assert_eq!(fr0["response"]["status"], "ok");
            assert_eq!(fr0["response"]["foreground_window"], "Glide Data Studio");
            assert_eq!(fr0["response"]["focused_control"], "Button: Run Diagnostics");
            assert_eq!(fr0["response"]["screen_updated"], true);
            assert_eq!(fr0["parts"][0]["inlineData"]["mimeType"], "image/png");
            let post_png = decode_base64(
                fr0["parts"][0]["inlineData"]["data"]
                    .as_str()
                    .expect("post png b64"),
            )
            .expect("decode post png");
            assert_eq!(post_png, frame_for_assert.bytes);

            ws.send(Message::Binary(
                br#"{"serverContent":{"turnComplete":true}}"#.to_vec(),
            ))
            .await
            .expect("send turnComplete");

            // Drain close frame cleanly
            let _ = ws.next().await;
        });

        let cfg = GeminiLiveConfig {
            api_key: "super-secret-live-key".to_string(),
            ws_url_override: Some(format!("ws://{addr}/?key=super-secret-live-key")),
            silent_act_mode: true,
            ..GeminiLiveConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-live-key"));
        assert!(dbg.contains("[REDACTED]"));

        let (transport, mut events) = GeminiLiveTransport::connect(cfg)
            .await
            .expect("connect loopback");
        assert!(transport.sliding_window_active());

        let frame = sample_png_frame();
        transport.send_frame(&frame).await.expect("send frame");
        transport.send_activity_start().await.expect("act start");
        transport
            .send_audio_pcm16(&pcm_samples)
            .await
            .expect("send audio");
        transport.send_activity_end().await.expect("act end");

        let mut saw_usage = false;
        let mut saw_suppressed = false;
        let mut got_call = None;

        while let Some(ev) = events.recv().await {
            match ev {
                TransportEvent::Usage {
                    image_tokens,
                    audio_tokens,
                    total_tokens,
                } => {
                    assert_eq!(image_tokens, 264);
                    assert_eq!(audio_tokens, 49);
                    assert_eq!(total_tokens, 313);
                    saw_usage = true;
                }
                TransportEvent::AudioSuppressed { bytes } => {
                    assert_eq!(bytes, 6);
                    saw_suppressed = true;
                }
                TransportEvent::ToolCall {
                    call_id,
                    tool_name,
                    action,
                    extra_calls,
                } => {
                    assert_eq!(call_id, "call_1");
                    assert_eq!(tool_name, "click");
                    assert!(extra_calls.is_empty());
                    got_call = Some(action);
                    break;
                }
                other => panic!("unexpected event before ToolCall: {other:?}"),
            }
        }

        assert!(saw_usage && saw_suppressed);
        match got_call.expect("ToolCall received") {
            Action::Click {
                x,
                y,
                target_label,
                control_type,
                button,
                double_click,
            } => {
                assert!((x - 470.0).abs() < 1e-4);
                assert!((y - 382.5).abs() < 1e-4);
                assert_eq!(target_label.as_deref(), Some("Run Diagnostics"));
                assert_eq!(control_type.as_deref(), Some("Button"));
                assert_eq!(button, MouseButton::Left);
                assert!(!double_click);
            }
            other => panic!("expected Click, got {other:?}"),
        }

        let feedback = ToolFeedback {
            call_id: "call_1".to_string(),
            tool_name: "click".to_string(),
            status: "ok".to_string(),
            foreground_window: Some("Glide Data Studio".to_string()),
            focused_control: Some("Button: Run Diagnostics".to_string()),
            screen_updated: true,
            detail: "clicked".to_string(),
            nearest_elements: Vec::new(),
            extra_calls_to_ack: Vec::new(),
        };
        transport
            .send_tool_feedback(&feedback, Some(&frame))
            .await
            .expect("send tool feedback");

        let next_ev = events.recv().await.expect("TurnComplete event");
        assert!(matches!(next_ev, TransportEvent::TurnComplete));

        transport.close().await.expect("close transport");
        server_task.await.expect("server task clean");
    }

    #[tokio::test]
    async fn gemini_live_transport_falls_back_when_sliding_window_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            // Attempt 1: reject slidingWindow before setupComplete
            let (tcp1, _) = listener.accept().await.expect("accept1");
            let mut ws1 = tokio_tungstenite::accept_async(tcp1).await.expect("ws1");
            let setup1 = read_ws_json(&mut ws1).await;
            assert!(setup1["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
            let _ = ws1.close(None).await;

            // Attempt 2: accept without contextWindowCompression
            let (tcp2, _) = listener.accept().await.expect("accept2");
            let mut ws2 = tokio_tungstenite::accept_async(tcp2).await.expect("ws2");
            let setup2 = read_ws_json(&mut ws2).await;
            assert!(setup2["setup"].get("contextWindowCompression").is_none());
            ws2.send(Message::Text(r#"{"setupComplete":{}}"#.to_string()))
                .await
                .expect("setupComplete");
            let _ = ws2.next().await;
        });

        let cfg = GeminiLiveConfig {
            ws_url_override: Some(format!("ws://{addr}")),
            enable_audio_transcription: false,
            ..GeminiLiveConfig::default()
        };
        let (transport, _events) = GeminiLiveTransport::connect(cfg)
            .await
            .expect("fallback connect");
        assert!(!transport.sliding_window_active());
        assert!(!transport.audio_transcription_active());
        transport.close().await.expect("close");
        server.await.expect("server");
    }

    #[tokio::test]
    async fn gemini_live_transport_parses_transcriptions_and_falls_back_preserving_sliding_window() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            // Attempt 1: reject setup with audio transcription enabled
            let (tcp1, _) = listener.accept().await.expect("accept1");
            let mut ws1 = tokio_tungstenite::accept_async(tcp1).await.expect("ws1");
            let setup1 = read_ws_json(&mut ws1).await;
            assert!(setup1["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
            assert!(setup1["setup"]["inputAudioTranscription"].is_object());
            assert!(setup1["setup"]["outputAudioTranscription"].is_object());
            let _ = ws1.close(None).await;

            // Attempt 2: accept slidingWindow without transcription, then emit both transcripts
            let (tcp2, _) = listener.accept().await.expect("accept2");
            let mut ws2 = tokio_tungstenite::accept_async(tcp2).await.expect("ws2");
            let setup2 = read_ws_json(&mut ws2).await;
            assert!(setup2["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
            assert!(setup2["setup"].get("inputAudioTranscription").is_none());
            assert!(setup2["setup"].get("outputAudioTranscription").is_none());
            ws2.send(Message::Text(r#"{"setupComplete":{}}"#.to_string()))
                .await
                .expect("setupComplete");

            ws2.send(Message::Text(
                json!({
                    "serverContent": {
                        "inputTranscription": { "text": "open chrome" },
                        "outputTranscription": { "text": "Window is elevated." },
                        "turnComplete": true
                    }
                })
                .to_string(),
            ))
            .await
            .expect("send transcriptions");
            let _ = ws2.next().await;
        });

        let cfg = GeminiLiveConfig {
            ws_url_override: Some(format!("ws://{addr}")),
            ..GeminiLiveConfig::default()
        };
        let (transport, mut events) = GeminiLiveTransport::connect(cfg)
            .await
            .expect("connect fallback");
        assert!(transport.sliding_window_active());
        assert!(!transport.audio_transcription_active());

        let mut got_input = String::new();
        let mut got_output = String::new();
        let mut got_turn = false;
        while let Some(ev) = events.recv().await {
            match ev {
                TransportEvent::InputTranscript { text } => got_input.push_str(&text),
                TransportEvent::ModelText {
                    text,
                    is_transcription,
                } => {
                    assert!(is_transcription);
                    got_output.push_str(&text);
                }
                TransportEvent::TurnComplete => {
                    got_turn = true;
                    break;
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(got_input, "open chrome");
        assert_eq!(got_output, "Window is elevated.");
        assert!(got_turn);

        transport.close().await.expect("close");
        server.await.expect("server");
    }

    #[tokio::test]
    async fn warm_handover_rotates_idle_socket_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            // Socket A
            let (tcp_a, _) = listener.accept().await.expect("accept A");
            let mut ws_a = tokio_tungstenite::accept_async(tcp_a).await.expect("ws A");
            let _ = read_ws_json(&mut ws_a).await;
            ws_a.send(Message::Text(r#"{"setupComplete":{}}"#.to_string()))
                .await
                .expect("setupA");
            let frame_a = read_ws_json(&mut ws_a).await;
            assert_eq!(frame_a["realtimeInput"]["video"]["mimeType"], "image/png");

            // Socket B
            let (tcp_b, _) = listener.accept().await.expect("accept B");
            let mut ws_b = tokio_tungstenite::accept_async(tcp_b).await.expect("ws B");
            let setup_b = read_ws_json(&mut ws_b).await;
            let sys_txt = setup_b["setup"]["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .expect("system text");
            assert!(sys_txt.contains("Step 1 completed"));
            ws_b.send(Message::Text(r#"{"setupComplete":{}}"#.to_string()))
                .await
                .expect("setupB");
            // Warm frame sent automatically during rotation
            let frame_b = read_ws_json(&mut ws_b).await;
            assert_eq!(frame_b["realtimeInput"]["video"]["mimeType"], "image/png");

            // Socket A closes cleanly without triggering spurious Closed event on client
            let _ = ws_a.next().await;
            ws_b.send(Message::Text(
                r#"{"serverContent":{"turnComplete":true}}"#.to_string(),
            ))
            .await
            .expect("turnComplete B");
            let _ = ws_b.next().await;
        });

        let cfg = GeminiLiveConfig {
            ws_url_override: Some(format!("ws://{addr}")),
            ..GeminiLiveConfig::default()
        };
        let (warm, mut events) =
            WarmHandoverTransport::connect(cfg, Duration::from_millis(1), 100_000)
                .await
                .expect("connect warm");

        warm.send_frame(&sample_png_frame())
            .await
            .expect("send frame A");
        tokio::time::sleep(Duration::from_millis(10)).await;

        let rotated = warm
            .maybe_rotate_while_idle(Some("Step 1 completed"))
            .await
            .expect("rotate");
        assert!(rotated);

        let ev = events.recv().await.expect("recv from B");
        assert!(
            matches!(ev, TransportEvent::TurnComplete),
            "expected TurnComplete from Socket B without Socket A Closed event, got {ev:?}"
        );

        warm.close().await.expect("close warm");
        server.await.expect("server");
    }

    #[test]
    fn parses_all_five_tools_and_serializes_extra_calls() {
        let click = parse_function_call(&json!({
            "id": "c1",
            "name": "click",
            "args": { "x": "500", "y": 250.5, "target_label": "Save", "control_type": "Button", "button": "right", "double_click": true }
        }))
        .unwrap();
        assert!(matches!(
            click.2,
            Action::Click {
                button: MouseButton::Right,
                double_click: true,
                ..
            }
        ));

        let tt = parse_function_call(&json!({
            "id": "c2",
            "name": "type_text",
            "args": { "text": "hello", "press_enter": true }
        }))
        .unwrap();
        assert!(matches!(
            tt.2,
            Action::TypeText {
                press_enter: true,
                ..
            }
        ));

        let kc = parse_function_call(&json!({
            "id": "c3",
            "name": "key_chord",
            "args": { "keys": ["ctrl", "c"] }
        }))
        .unwrap();
        assert!(matches!(kc.2, Action::KeyChord { .. }));

        let sc = parse_function_call(&json!({
            "id": "c4",
            "name": "scroll",
            "args": { "x": 400, "y": 400, "delta_y": -3.0 }
        }))
        .unwrap();
        assert!(matches!(sc.2, Action::Scroll { delta_y: -3, .. }));

        let mv = parse_function_call(&json!({
            "id": "c5",
            "name": "move_cursor",
            "args": { "x": 120, "y": 880 }
        }))
        .unwrap();
        assert!(matches!(mv.2, Action::Move { .. }));

        let fb = ToolFeedback {
            call_id: "c1".into(),
            tool_name: "click".into(),
            status: "no_effect".into(),
            foreground_window: Some("App".into()),
            focused_control: None,
            screen_updated: false,
            detail: "no change".into(),
            nearest_elements: vec![NearestElementHint {
                label: "Export CSV".into(),
                control_type: "Button".into(),
                x_norm: 534,
                y_norm: 382,
            }],
            extra_calls_to_ack: vec![("c2".into(), "type_text".into())],
        };
        let payload = build_tool_response_payload(&fb, None);
        let frs = payload["toolResponse"]["functionResponses"]
            .as_array()
            .unwrap();
        assert_eq!(frs.len(), 2);
        assert_eq!(frs[1]["id"], "c2");
        assert_eq!(
            frs[1]["response"]["status"],
            "skipped_wait_for_updated_screen"
        );
        assert_eq!(frs[0]["response"]["nearest_elements"][0]["label"], "Export CSV");
    }

    #[test]
    fn flash_lite_transport_redacts_secret_in_debug() {
        let (tr, _rx) = GeminiFlashLiteTransport::with_api_key("my-secret-flash-key", None)
            .expect("init flash lite transport");
        let dbg = format!("{tr:?}");
        assert!(!dbg.contains("my-secret-flash-key"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn harness_control_tools_parse_cancel_and_close() {
        let (tx, mut rx) = mpsc::channel(8);
        let tokens = AtomicU32::new(0);

        let cancel_msg = json!({
            "toolCall": {
                "functionCalls": [{
                    "id": "ctrl_1",
                    "name": "cancel_execution",
                    "args": { "reason": "user said stop" }
                }]
            }
        });
        handle_server_json(cancel_msg.to_string().as_bytes(), true, &tokens, &tx).await;
        match rx.recv().await.expect("cancel event") {
            TransportEvent::HarnessControl {
                call_id,
                tool_name,
                command,
                reason,
                ..
            } => {
                assert_eq!(call_id, "ctrl_1");
                assert_eq!(tool_name, "cancel_execution");
                assert_eq!(command, HarnessCommand::CancelExecution);
                assert_eq!(reason.as_deref(), Some("user said stop"));
            }
            other => panic!("expected HarnessControl::CancelExecution, got {other:?}"),
        }

        let close_msg = json!({
            "toolCall": {
                "functionCalls": [{
                    "id": "ctrl_2",
                    "name": "close_harness",
                    "args": { "reason": "user said bye" }
                }]
            }
        });
        handle_server_json(close_msg.to_string().as_bytes(), true, &tokens, &tx).await;
        match rx.recv().await.expect("close event") {
            TransportEvent::HarnessControl {
                call_id,
                tool_name,
                command,
                reason,
                ..
            } => {
                assert_eq!(call_id, "ctrl_2");
                assert_eq!(tool_name, "close_harness");
                assert_eq!(command, HarnessCommand::CloseHarness);
                assert_eq!(reason.as_deref(), Some("user said bye"));
            }
            other => panic!("expected HarnessControl::CloseHarness, got {other:?}"),
        }
    }
}
