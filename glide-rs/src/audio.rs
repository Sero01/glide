use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ort::value::{Tensor, ValueType};
use ringbuf::traits::{Consumer, Observer, Producer, RingBuffer, Split};
use ringbuf::HeapRb;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub const VAD_SAMPLE_RATE: u32 = 16_000;
pub const VAD_FRAME_SAMPLES: usize = 512;
pub const VAD_CONTEXT_SAMPLES: usize = 64;
pub const VAD_CHUNK_SAMPLES: usize = 640;
pub const VAD_PREROLL_SAMPLES: usize = 4096;

/// Report summary of local audio device & Silero VAD ONNX readiness.
#[derive(Debug, Clone)]
pub struct AudioDoctorReport {
    pub default_input_device: Option<String>,
    pub silero_vad_loaded: bool,
    pub silero_vad_inputs: Vec<String>,
    pub silero_vad_outputs: Vec<String>,
}

static ORT_ENV: Mutex<Option<ort::environment::Environment>> = Mutex::new(None);

fn shared_ort_env() -> Result<ort::environment::Environment> {
    let mut guard = ORT_ENV
        .lock()
        .map_err(|_| anyhow!("ONNX Runtime environment mutex poisoned"))?;
    if let Some(env) = guard.as_ref() {
        return Ok(env.clone());
    }
    let env = ort::init()
        .build()
        .map_err(|e| anyhow!("initialize ONNX Runtime environment: {e}"))?;
    *guard = Some(env.clone());
    Ok(env)
}

/// Verify that `cpal` can query the WASAPI host and `ort` can load `silero_vad.onnx`.
pub fn doctor_check(model_path: &Path) -> Result<AudioDoctorReport> {
    let host = cpal::default_host();
    let default_input_device = host.default_input_device().and_then(|d| d.name().ok());

    let env = shared_ort_env()?;

    let session = ort::session::Session::builder(&env)
        .map_err(|e| anyhow!("create ONNX Runtime session builder: {e}"))?
        .with_intra_threads(1)
        .map_err(|e| anyhow!("configure intra_threads: {e}"))?
        .commit_from_file(model_path)
        .map_err(|e| {
            anyhow!(
                "load Silero VAD ONNX model from {}: {e}",
                model_path.display()
            )
        })?;

    let silero_vad_inputs = session
        .inputs()
        .iter()
        .map(|i| i.name().to_string())
        .collect();
    let silero_vad_outputs = session
        .outputs()
        .iter()
        .map(|o| o.name().to_string())
        .collect();

    Ok(AudioDoctorReport {
        default_input_device,
        silero_vad_loaded: true,
        silero_vad_inputs,
        silero_vad_outputs,
    })
}

/// Hysteresis & onset/offset tuning for client-driven Silero VAD v5.
#[derive(Debug, Clone)]
pub struct VadConfig {
    pub speech_threshold: f32,
    pub silence_threshold: f32,
    pub speech_start_frames: u32,
    pub silence_end_frames: u32,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            speech_threshold: 0.50,
            silence_threshold: 0.35,
            speech_start_frames: 2,
            silence_end_frames: 10,
        }
    }
}

/// Events emitted by [`SileroVadProcessor`] and [`MicCaptureGuard`].
#[derive(Debug, Clone)]
pub enum VadEvent {
    /// Fired on speech onset; includes ~256 ms (4,096 samples) of pre-roll 16 kHz PCM16 so initial consonants aren't clipped.
    SpeechStart { preroll_pcm16: Vec<i16> },
    /// 40 ms (640 samples at 16 kHz) PCM16 chunk emitted while speech is active (and final <640 tail before SpeechEnd).
    SpeechChunk { pcm16: Vec<i16> },
    /// Fired once trailing silence exceeds `min_silence_ms` (~320 ms), triggering immediate `realtimeInput.activityEnd`.
    SpeechEnd { duration_ms: f64 },
}

/// Stateful `ort` Silero VAD v5 processor operating on `16 kHz` mono PCM16 audio
/// with a `256 ms` (`4,096`-sample) lock-free pre-roll ring buffer and hysteresis state machine.
pub struct SileroVadProcessor {
    session: ort::session::Session,
    state: Vec<f32>,
    context: [f32; VAD_CONTEXT_SAMPLES],
    use_context: bool,
    sr_is_scalar: bool,
    config: VadConfig,
    preroll: HeapRb<i16>,
    pending_512: Vec<i16>,
    speech_accum: Vec<i16>,
    in_speech: bool,
    consec_speech: u32,
    consec_silence: u32,
    speech_samples_count: usize,
}

impl SileroVadProcessor {
    pub fn new(model_path: &Path, config: VadConfig) -> Result<Self> {
        let env = shared_ort_env()?;

        let session = ort::session::Session::builder(&env)
            .map_err(|e| anyhow!("create ONNX Runtime session builder: {e}"))?
            .with_intra_threads(1)
            .map_err(|e| anyhow!("configure intra_threads: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| {
                anyhow!(
                    "load Silero VAD ONNX model from {}: {e}",
                    model_path.display()
                )
            })?;

        let mut sr_is_scalar = true;
        let mut use_context = true;
        for input in session.inputs() {
            if input.name() == "sr" {
                if let ValueType::Tensor { shape, .. } = input.dtype() {
                    sr_is_scalar = shape.is_empty();
                }
            } else if input.name() == "input" {
                if let ValueType::Tensor { shape, .. } = input.dtype() {
                    if shape.len() == 2 && shape[1] == VAD_FRAME_SAMPLES as i64 {
                        use_context = false;
                    }
                }
            }
        }

        debug!(
            sr_is_scalar,
            use_context,
            model = %model_path.display(),
            "Initialized Silero VAD v5 ORT session"
        );

        Ok(Self {
            session,
            state: vec![0.0_f32; 2 * 1 * 128],
            context: [0.0_f32; VAD_CONTEXT_SAMPLES],
            use_context,
            sr_is_scalar,
            config,
            preroll: HeapRb::<i16>::new(VAD_PREROLL_SAMPLES),
            pending_512: Vec::with_capacity(VAD_FRAME_SAMPLES * 2),
            speech_accum: Vec::with_capacity(VAD_CHUNK_SAMPLES * 2),
            in_speech: false,
            consec_speech: 0,
            consec_silence: 0,
            speech_samples_count: 0,
        })
    }

    #[allow(dead_code)]
    pub fn is_speaking(&self) -> bool {
        self.in_speech
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.preroll.clear();
        self.pending_512.clear();
        self.speech_accum.clear();
        self.in_speech = false;
        self.consec_speech = 0;
        self.consec_silence = 0;
        self.speech_samples_count = 0;
    }

    /// Run a single `512`-sample (`32 ms`) Silero VAD v5 step and return speech probability `[0.0..1.0]`.
    pub fn step_probability(&mut self, frame_512: &[i16]) -> Result<f32> {
        if frame_512.len() != VAD_FRAME_SAMPLES {
            return Err(anyhow!(
                "Silero VAD expects {VAD_FRAME_SAMPLES} samples per step, got {}",
                frame_512.len()
            ));
        }

        let win_len = if self.use_context {
            VAD_CONTEXT_SAMPLES + VAD_FRAME_SAMPLES
        } else {
            VAD_FRAME_SAMPLES
        };
        let mut input_vec = Vec::with_capacity(win_len);
        if self.use_context {
            input_vec.extend_from_slice(&self.context);
        }
        for &s in frame_512 {
            input_vec.push(f32::from(s) / 32768.0);
        }
        if self.use_context {
            self.context
                .copy_from_slice(&input_vec[VAD_FRAME_SAMPLES..VAD_CONTEXT_SAMPLES + VAD_FRAME_SAMPLES]);
        }

        let input_tensor = Tensor::from_array(([1usize, win_len], input_vec))
            .map_err(|e| anyhow!("build VAD input tensor: {e}"))?;
        let state_tensor = Tensor::from_array(([2usize, 1, 128], self.state.clone()))
            .map_err(|e| anyhow!("build VAD state tensor: {e}"))?;
        let sr_tensor = if self.sr_is_scalar {
            Tensor::from_array(((), vec![i64::from(VAD_SAMPLE_RATE)]))
                .map_err(|e| anyhow!("build VAD sr scalar tensor: {e}"))?
                .into_dyn()
        } else {
            Tensor::from_array(([1usize], vec![i64::from(VAD_SAMPLE_RATE)]))
                .map_err(|e| anyhow!("build VAD sr 1D tensor: {e}"))?
                .into_dyn()
        };

        let outputs = self
            .session
            .run(ort::inputs![
                "input" => input_tensor,
                "state" => state_tensor,
                "sr" => sr_tensor,
            ])
            .map_err(|e| anyhow!("run Silero VAD session: {e}"))?;

        let (_, prob_slice) = outputs["output"]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("extract VAD output probability: {e}"))?;
        let prob = *prob_slice
            .first()
            .ok_or_else(|| anyhow!("Silero VAD returned empty output tensor"))?;

        let (_, next_state) = outputs["stateN"]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow!("extract VAD stateN tensor: {e}"))?;
        if next_state.len() == self.state.len() {
            self.state.copy_from_slice(next_state);
        }

        Ok(prob)
    }

    /// Feed `16 kHz` mono `i16` samples and emit any triggered [`VadEvent`]s.
    pub fn push_samples(&mut self, samples: &[i16]) -> Result<Vec<VadEvent>> {
        self.pending_512.extend_from_slice(samples);
        let mut events = Vec::new();
        let mut consumed = 0usize;

        while consumed + VAD_FRAME_SAMPLES <= self.pending_512.len() {
            let mut frame = [0i16; VAD_FRAME_SAMPLES];
            frame.copy_from_slice(&self.pending_512[consumed..consumed + VAD_FRAME_SAMPLES]);
            consumed += VAD_FRAME_SAMPLES;

            let prob = self.step_probability(&frame)?;

            if !self.in_speech {
                self.preroll.push_slice_overwrite(&frame);

                if prob >= self.config.speech_threshold {
                    self.consec_speech += 1;
                    if self.consec_speech >= self.config.speech_start_frames {
                        self.in_speech = true;
                        self.consec_silence = 0;
                        self.speech_samples_count =
                            (self.consec_speech as usize) * VAD_FRAME_SAMPLES;

                        let occ = self.preroll.occupied_len();
                        let mut preroll_pcm16 = vec![0i16; occ];
                        let popped = self.preroll.pop_slice(&mut preroll_pcm16);
                        preroll_pcm16.truncate(popped);
                        self.speech_accum.clear();
                        events.push(VadEvent::SpeechStart { preroll_pcm16 });
                    }
                } else {
                    self.consec_speech = 0;
                }
            } else {
                self.speech_samples_count += VAD_FRAME_SAMPLES;
                self.speech_accum.extend_from_slice(&frame);

                while self.speech_accum.len() >= VAD_CHUNK_SAMPLES {
                    let pcm16: Vec<i16> = self.speech_accum.drain(..VAD_CHUNK_SAMPLES).collect();
                    events.push(VadEvent::SpeechChunk { pcm16 });
                }

                if prob < self.config.silence_threshold {
                    self.consec_silence += 1;
                    if self.consec_silence >= self.config.silence_end_frames {
                        if !self.speech_accum.is_empty() {
                            let tail = std::mem::take(&mut self.speech_accum);
                            events.push(VadEvent::SpeechChunk { pcm16: tail });
                        }
                        let duration_ms =
                            (self.speech_samples_count as f64) * 1000.0 / f64::from(VAD_SAMPLE_RATE);
                        events.push(VadEvent::SpeechEnd { duration_ms });
                        self.in_speech = false;
                        self.consec_speech = 0;
                        self.consec_silence = 0;
                        self.speech_samples_count = 0;
                    }
                } else {
                    self.consec_silence = 0;
                }
            }
        }

        if consumed > 0 {
            self.pending_512.drain(..consumed);
        }

        Ok(events)
    }
}

/// Zero-allocation mono downmixer + linear resampler to `16 kHz` `i16`.
/// Suitable for running directly inside the real-time WASAPI audio callback.
#[derive(Debug, Clone)]
pub struct LinearMonoResampler {
    channels: usize,
    step: f64,
    pos: f64,
    prev_sample: f32,
    has_prev: bool,
}

impl LinearMonoResampler {
    pub fn new(input_rate_hz: u32, channels: u16) -> Self {
        let ch = usize::from(channels.max(1));
        let rate = input_rate_hz.max(1);
        Self {
            channels: ch,
            step: f64::from(rate) / f64::from(VAD_SAMPLE_RATE),
            pos: 0.0,
            prev_sample: 0.0,
            has_prev: false,
        }
    }

    #[inline]
    pub fn push_mono_sample<F: FnMut(i16)>(&mut self, cur: f32, mut emit: F) {
        if !self.has_prev {
            self.prev_sample = cur;
            self.has_prev = true;
            return;
        }
        while self.pos < 1.0 {
            let t = self.pos as f32;
            let interp = self.prev_sample + (cur - self.prev_sample) * t;
            let pcm = (interp.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            emit(pcm);
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.prev_sample = cur;
    }

    /// Process interleaved `f32` frames using a fixed stack buffer (zero heap allocations).
    pub fn process_f32_with<F: FnMut(&[i16])>(&mut self, interleaved: &[f32], mut flush_chunk: F) {
        let ch = self.channels;
        let inv_ch = 1.0 / (ch as f32);
        let mut buf = [0i16; 256];
        let mut len = 0usize;

        for frame in interleaved.chunks_exact(ch) {
            let sum: f32 = frame.iter().copied().sum();
            let mono = (sum * inv_ch).clamp(-1.0, 1.0);
            self.push_mono_sample(mono, |s| {
                buf[len] = s;
                len += 1;
                if len == buf.len() {
                    flush_chunk(&buf[..len]);
                    len = 0;
                }
            });
        }
        if len > 0 {
            flush_chunk(&buf[..len]);
        }
    }

    /// Process interleaved `i16` frames using a fixed stack buffer (zero heap allocations).
    pub fn process_i16_with<F: FnMut(&[i16])>(&mut self, interleaved: &[i16], mut flush_chunk: F) {
        let ch = self.channels;
        let inv_ch = 1.0 / (ch as f32);
        let mut buf = [0i16; 256];
        let mut len = 0usize;

        for frame in interleaved.chunks_exact(ch) {
            let mut sum = 0.0_f32;
            for &s in frame {
                sum += f32::from(s) / 32768.0;
            }
            let mono = (sum * inv_ch).clamp(-1.0, 1.0);
            self.push_mono_sample(mono, |s| {
                buf[len] = s;
                len += 1;
                if len == buf.len() {
                    flush_chunk(&buf[..len]);
                    len = 0;
                }
            });
        }
        if len > 0 {
            flush_chunk(&buf[..len]);
        }
    }

    /// Process interleaved `u16` frames using a fixed stack buffer (zero heap allocations).
    pub fn process_u16_with<F: FnMut(&[i16])>(&mut self, interleaved: &[u16], mut flush_chunk: F) {
        let ch = self.channels;
        let inv_ch = 1.0 / (ch as f32);
        let mut buf = [0i16; 256];
        let mut len = 0usize;

        for frame in interleaved.chunks_exact(ch) {
            let mut sum = 0.0_f32;
            for &s in frame {
                sum += (f32::from(s) - 32768.0) / 32768.0;
            }
            let mono = (sum * inv_ch).clamp(-1.0, 1.0);
            self.push_mono_sample(mono, |s| {
                buf[len] = s;
                len += 1;
                if len == buf.len() {
                    flush_chunk(&buf[..len]);
                    len = 0;
                }
            });
        }
        if len > 0 {
            flush_chunk(&buf[..len]);
        }
    }
}

/// Owns the lock-free WASAPI `cpal` input stream and dedicated `"glide-vad"` processing thread.
/// `Send + Sync` because the `!Send` `cpal::Stream` lives exclusively inside the worker thread.
pub struct MicCaptureGuard {
    pub device_name: String,
    pub device_sample_rate: u32,
    pub device_channels: u16,
    stop: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl MicCaptureGuard {
    pub fn start(
        model_path: &Path,
        vad_config: VadConfig,
        tx: mpsc::Sender<VadEvent>,
        barge_in_flag: Option<Arc<AtomicBool>>,
        muted_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        let model_path = model_path.to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(String, u32, u16)>>(1);

        let join_handle = thread::Builder::new()
            .name("glide-vad".to_string())
            .spawn(move || {
                run_mic_vad_worker(
                    &model_path,
                    vad_config,
                    tx,
                    barge_in_flag,
                    muted_flag,
                    worker_stop,
                    ready_tx,
                );
            })
            .context("spawn glide-vad worker thread")?;

        match ready_rx.recv() {
            Ok(Ok((device_name, device_sample_rate, device_channels))) => Ok(Self {
                device_name,
                device_sample_rate,
                device_channels,
                stop,
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = join_handle.join();
                Err(anyhow!("glide-vad worker terminated before signaling ready"))
            }
        }
    }
}

impl Drop for MicCaptureGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

fn run_mic_vad_worker(
    model_path: &Path,
    vad_config: VadConfig,
    tx: mpsc::Sender<VadEvent>,
    barge_in_flag: Option<Arc<AtomicBool>>,
    muted_flag: Option<Arc<AtomicBool>>,
    stop: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(String, u32, u16)>>,
) {
    let mut vad = match SileroVadProcessor::new(model_path, vad_config) {
        Ok(v) => v,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let host = cpal::default_host();
    let Some(device) = host.default_input_device() else {
        let _ = ready_tx.send(Err(anyhow!("No default WASAPI input device found")));
        return;
    };
    let dev_name = device.name().unwrap_or_else(|_| "Unknown Input".to_string());
    let supported_cfg = match device.default_input_config() {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("query default input config for {dev_name}: {err}")));
            return;
        }
    };

    let sample_format = supported_cfg.sample_format();
    let stream_cfg: cpal::StreamConfig = supported_cfg.into();
    let in_rate = stream_cfg.sample_rate.0;
    let in_channels = stream_cfg.channels;

    // 4-second lock-free SPSC ring buffer between real-time WASAPI thread and VAD thread.
    let rb = HeapRb::<i16>::new((VAD_SAMPLE_RATE as usize) * 4);
    let (mut prod, mut cons) = rb.split();
    let mut resampler = LinearMonoResampler::new(in_rate, in_channels);

    let err_cb = |err| {
        warn!(error = %err, "WASAPI input stream error");
    };

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &stream_cfg,
            move |data: &[f32], _| {
                resampler.process_f32_with(data, |chunk| {
                    let _ = prod.push_slice(chunk);
                });
            },
            err_cb,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            &stream_cfg,
            move |data: &[i16], _| {
                resampler.process_i16_with(data, |chunk| {
                    let _ = prod.push_slice(chunk);
                });
            },
            err_cb,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            &stream_cfg,
            move |data: &[u16], _| {
                resampler.process_u16_with(data, |chunk| {
                    let _ = prod.push_slice(chunk);
                });
            },
            err_cb,
            None,
        ),
        other => {
            let _ = ready_tx.send(Err(anyhow!(
                "Unsupported WASAPI input sample format: {other:?}"
            )));
            return;
        }
    };

    let stream = match stream {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!("build WASAPI input stream: {err}")));
            return;
        }
    };

    if let Err(err) = stream.play() {
        let _ = ready_tx.send(Err(anyhow!("start WASAPI input stream: {err}")));
        return;
    }

    info!(
        device = %dev_name,
        sample_rate = in_rate,
        channels = in_channels,
        ?sample_format,
        "WASAPI 16 kHz capture + Silero VAD worker started"
    );
    let _ = ready_tx.send(Ok((dev_name, in_rate, in_channels)));

    let mut drain_buf = [0i16; 2048];
    let mut was_muted = false;
    while !stop.load(Ordering::Acquire) {
        let mut drained_any = false;
        let is_muted = muted_flag
            .as_ref()
            .is_some_and(|m| m.load(Ordering::Acquire));
        if is_muted && !was_muted {
            if vad.is_speaking() {
                let _ = tx.blocking_send(VadEvent::SpeechEnd { duration_ms: 0.0 });
            }
            vad.reset();
            was_muted = true;
        } else if !is_muted && was_muted {
            vad.reset();
            was_muted = false;
        }
        loop {
            let n = cons.pop_slice(&mut drain_buf);
            if n == 0 {
                break;
            }
            drained_any = true;
            if is_muted {
                continue;
            }
            match vad.push_samples(&drain_buf[..n]) {
                Ok(events) => {
                    for ev in events {
                        if matches!(ev, VadEvent::SpeechStart { .. }) {
                            if let Some(flag) = &barge_in_flag {
                                flag.store(true, Ordering::Release);
                            }
                        }
                        if tx.blocking_send(ev).is_err() {
                            stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err, "Silero VAD inference error");
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        if !drained_any && !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    }

    drop(stream);
    info!("WASAPI capture + Silero VAD worker exited cleanly");
}

/// Deterministic RIFF/WAVE loader returning `16 kHz` mono PCM16 samples.
/// Handles extra RIFF chunks (`LIST`, `fact`, `JUNK`, etc.), downmixes multi-channel audio,
/// and linearly resamples when `sample_rate != 16000`.
pub fn load_wav_mono_16khz(path: &Path) -> Result<Vec<i16>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("read WAV file {}", path.display()))?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(anyhow!("{} is not a valid RIFF/WAVE file", path.display()));
    }

    let mut audio_format: Option<u16> = None;
    let mut channels: Option<u16> = None;
    let mut sample_rate: Option<u32> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;

        let end = offset.saturating_add(chunk_size).min(bytes.len());
        let payload = &bytes[offset..end];

        if chunk_id == b"fmt " {
            if payload.len() < 16 {
                return Err(anyhow!("WAV 'fmt ' chunk too short ({} bytes)", payload.len()));
            }
            let fmt = u16::from_le_bytes([payload[0], payload[1]]);
            let ch = u16::from_le_bytes([payload[2], payload[3]]);
            let sr = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bps = u16::from_le_bytes([payload[14], payload[15]]);
            audio_format = Some(fmt);
            channels = Some(ch);
            sample_rate = Some(sr);
            bits_per_sample = Some(bps);
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
        }

        // RIFF chunks are word-aligned (padded to even byte boundary).
        offset = end + (chunk_size & 1);
    }

    let fmt = audio_format.ok_or_else(|| anyhow!("WAV missing 'fmt ' chunk"))?;
    let ch = channels.ok_or_else(|| anyhow!("WAV missing channel count"))?.max(1);
    let sr = sample_rate.ok_or_else(|| anyhow!("WAV missing sample rate"))?;
    let bps = bits_per_sample.ok_or_else(|| anyhow!("WAV missing bits_per_sample"))?;
    let raw_data = data_slice.ok_or_else(|| anyhow!("WAV missing 'data' chunk"))?;

    if fmt != 1 || bps != 16 {
        return Err(anyhow!(
            "Unsupported WAV format (expected PCM16 format=1 bps=16, got format={fmt} bps={bps})"
        ));
    }

    let sample_count = raw_data.len() / 2;
    let mut interleaved = Vec::with_capacity(sample_count);
    for pair in raw_data.chunks_exact(2) {
        interleaved.push(i16::from_le_bytes([pair[0], pair[1]]));
    }

    if ch == 1 && sr == VAD_SAMPLE_RATE {
        return Ok(interleaved);
    }

    if sr == VAD_SAMPLE_RATE {
        let ch_usize = usize::from(ch);
        let mut mono = Vec::with_capacity(interleaved.len() / ch_usize);
        for frame in interleaved.chunks_exact(ch_usize) {
            let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
            mono.push((sum / (ch_usize as i32)).clamp(i16::MIN as i32, i16::MAX as i32) as i16);
        }
        return Ok(mono);
    }

    let mut resampler = LinearMonoResampler::new(sr, ch);
    let expected_out = ((interleaved.len() / usize::from(ch)) as f64 * f64::from(VAD_SAMPLE_RATE)
        / f64::from(sr))
    .ceil() as usize
        + 16;
    let mut out = Vec::with_capacity(expected_out);
    resampler.process_i16_with(&interleaved, |chunk| {
        out.extend_from_slice(chunk);
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_asset_path(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
    }

    #[test]
    fn silero_vad_detects_speech_in_prototype_wav() {
        let model_path = test_asset_path("assets/silero_vad.onnx");
        let wav_path = test_asset_path("../prototype/instruction.wav");

        let mut samples = load_wav_mono_16khz(&wav_path).expect("load prototype instruction.wav");
        assert!(
            samples.len() > 16_000,
            "expected >1 s of 16 kHz audio, got {} samples",
            samples.len()
        );
        // Append 600 ms of zero-silence so trailing silence cleanly closes the utterance.
        samples.extend(std::iter::repeat_n(0i16, 9600));

        let mut vad =
            SileroVadProcessor::new(&model_path, VadConfig::default()).expect("init Silero VAD");

        let mut speech_starts = 0usize;
        let mut full_640_chunks = 0usize;
        let mut tail_chunks = 0usize;
        let mut speech_ends = Vec::new();
        let mut min_prob = f32::MAX;
        let mut max_prob = f32::MIN;

        // First verify raw probability distribution across 512-sample frames on a fresh instance,
        // and verify state machine events on the processor.
        let mut probe_vad =
            SileroVadProcessor::new(&model_path, VadConfig::default()).expect("init probe VAD");
        for win in samples.chunks_exact(VAD_FRAME_SAMPLES) {
            let p = probe_vad.step_probability(win).expect("step prob");
            min_prob = min_prob.min(p);
            max_prob = max_prob.max(p);
        }
        assert!(
            max_prob > 0.70,
            "expected Silero VAD speech probability > 0.70, got max_prob={max_prob:.3}"
        );
        assert!(
            min_prob < 0.20,
            "expected Silero VAD silence probability < 0.20, got min_prob={min_prob:.3}"
        );

        for chunk in samples.chunks(160) {
            let events = vad.push_samples(chunk).expect("push samples");
            for ev in events {
                match ev {
                    VadEvent::SpeechStart { preroll_pcm16 } => {
                        speech_starts += 1;
                        assert!(
                            !preroll_pcm16.is_empty() && preroll_pcm16.len() <= VAD_PREROLL_SAMPLES,
                            "unexpected preroll length {}",
                            preroll_pcm16.len()
                        );
                    }
                    VadEvent::SpeechChunk { pcm16 } => {
                        if pcm16.len() == VAD_CHUNK_SAMPLES {
                            full_640_chunks += 1;
                        } else {
                            assert!(pcm16.len() < VAD_CHUNK_SAMPLES && !pcm16.is_empty());
                            tail_chunks += 1;
                        }
                    }
                    VadEvent::SpeechEnd { duration_ms } => {
                        speech_ends.push(duration_ms);
                    }
                }
            }
        }

        assert!(
            speech_starts >= 1,
            "expected at least 1 SpeechStart, got {speech_starts}"
        );
        assert!(
            full_640_chunks >= 5,
            "expected multiple 640-sample SpeechChunks, got {full_640_chunks}"
        );
        assert_eq!(
            speech_ends.len(),
            speech_starts,
            "expected matching SpeechEnd count (starts={speech_starts}, ends={speech_ends:?}, tail={tail_chunks})"
        );
        assert!(
            speech_ends[0] > 400.0,
            "expected active speech duration > 400 ms, got {:?}",
            speech_ends
        );
    }

    #[test]
    fn silero_vad_stays_idle_on_pure_silence() {
        let model_path = test_asset_path("assets/silero_vad.onnx");
        let mut vad =
            SileroVadProcessor::new(&model_path, VadConfig::default()).expect("init Silero VAD");
        let silence = vec![0i16; 16_000];
        let events = vad.push_samples(&silence).expect("push silence");
        assert!(
            events.is_empty(),
            "expected zero VAD events on 1 s of silence, got {events:?}"
        );
    }

    #[test]
    fn resampler_downmixes_and_resamples_48khz_stereo_to_16khz_mono() {
        let mut resampler = LinearMonoResampler::new(48_000, 2);
        // 4800 stereo frames = 100 ms at 48 kHz -> ~1600 mono frames at 16 kHz.
        let mut interleaved = Vec::with_capacity(4800 * 2);
        for _ in 0..4800 {
            interleaved.push(0.5_f32);
            interleaved.push(-0.5_f32);
        }
        let mut out = Vec::new();
        resampler.process_f32_with(&interleaved, |chunk| out.extend_from_slice(chunk));
        assert!((out.len() as i32 - 1600).abs() <= 2);
        assert!(out.iter().all(|&s| s == 0));

        // Constant non-zero signal should preserve sample amplitude accurately.
        let mut resampler2 = LinearMonoResampler::new(44_100, 2);
        let interleaved2 = vec![16_384_i16; 4410 * 2];
        let mut out2 = Vec::new();
        resampler2.process_i16_with(&interleaved2, |chunk| out2.extend_from_slice(chunk));
        assert!((out2.len() as i32 - 1600).abs() <= 4);
        assert!(out2.iter().all(|&s| (s - 16_384).abs() <= 2));
    }

    #[test]
    fn wav_loader_handles_extra_riff_chunks_and_48khz_stereo() {
        let mut wav = Vec::new();
        let mut data_pcm = Vec::new();
        // 480 stereo frames (10 ms @ 48 kHz) of constant 8192
        for _ in 0..480 {
            data_pcm.extend_from_slice(&8192_i16.to_le_bytes());
            data_pcm.extend_from_slice(&8192_i16.to_le_bytes());
        }
        let list_chunk_data = b"INFO";
        let mut body = Vec::new();
        body.extend_from_slice(b"WAVE");
        // LIST chunk before fmt
        body.extend_from_slice(b"LIST");
        body.extend_from_slice(&(list_chunk_data.len() as u32).to_le_bytes());
        body.extend_from_slice(list_chunk_data);
        // fmt chunk (16 bytes)
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&16u32.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes()); // PCM
        body.extend_from_slice(&2u16.to_le_bytes()); // stereo
        body.extend_from_slice(&48_000u32.to_le_bytes());
        body.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        body.extend_from_slice(&4u16.to_le_bytes());
        body.extend_from_slice(&16u16.to_le_bytes());
        // data chunk
        body.extend_from_slice(b"data");
        body.extend_from_slice(&(data_pcm.len() as u32).to_le_bytes());
        body.extend_from_slice(&data_pcm);

        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
        wav.extend_from_slice(&body);

        let tmp = std::env::temp_dir().join("glide_rs_test_wav_extra_chunks.wav");
        std::fs::write(&tmp, &wav).expect("write temp wav");
        let loaded = load_wav_mono_16khz(&tmp).expect("parse temp wav");
        let _ = std::fs::remove_file(&tmp);

        assert!((loaded.len() as i32 - 160).abs() <= 2);
        assert!(loaded.iter().all(|&s| (s - 8192).abs() <= 2));
    }
}
