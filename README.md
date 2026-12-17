# Glide

**Glide** is a low-latency, voice-driven Windows computer-use harness written in Rust (`glide-rs`). It streams live desktop frames over DXGI Desktop Duplication and microphone audio gated by local Silero VAD to `gemini-4-live` (`BidiGenerateContent` WebSocket), grounds returned coordinates against Windows UI Automation (UIA), executes actions via Win32 `SendInput`, and renders a capture-excluded Direct2D HUD.

- **Sub-second voice-to-click:** `613–619 ms` warm tool-call latency (`786.7 ms` post-speech to click with zero text prompt; `2.99 s` across a 3-step dynamic workflow).
- **Low token footprint:** `264` `IMAGE` tokens per `1280×720` frame and `~24` `AUDIO` tokens/sec (`650` prompt tokens for a full spoken single-step turn; `1,295` prompt tokens for a 3-step closed-loop chain).
- **Zero-copy local perception:** `13.27 ms` DXGI capture + resize + PNG encode (`10.1×` faster than Python GDI + NumPy), background COM STA UIA snapshots, and guarded semantic snapping (`0.00 px` snapped error across live UI tests).

---

## How It Works

```mermaid
flowchart LR
    DXGI["DXGI Desktop Duplication\n(Dirty Rects, 1280x720)"] --> Transport["GeminiLiveTransport\n(gemini-4-live WebSocket)"]
    MIC["WASAPI Mic (cpal)\n+ Silero VAD (ort)"] -->|"activityStart / 40ms PCM / activityEnd\n(speech_start forces fresh frame)"| Transport
    Transport -->|"toolCall(x, y, label, type)"| Snap["DPI v2 + Guarded UIA Snap\n(±48px >=0.55 sim / >=0.85 global)"]
    UIA["Background COM STA UIA\n(ArcSwap Snapshot)"] --> Snap
    Snap -.->|"Non-UIA fallback"| Crop["320x320 Crop-Zoom\n(gemini-3.5-flash-lite)"] --> Gate
    Snap --> Gate["Local Risk Gate + Kill Switch\n(2s cancelable HUD countdown)"]
    Gate --> Exec["Win32 SendInput\n+ Direct2D HUD (WDA_EXCLUDEFROMCAPTURE)"]
    Exec --> Settle["Post-Action Visual Settle\n(Dirty-rect & UIA quiesce)"]
    Settle -->|"Atomic toolResponse\n(inline PNG + UIA state)"| Transport
```

Key design choices validated in our prototypes and built into `glide-rs`:

1. **Client-driven Silero VAD (`-186.3 ms` per turn):** Local ONNX Silero VAD (`ort`) sends explicit `activityStart` / `activityEnd` markers instead of waiting for Gemini's server-side trailing silence timeout (`786.7 ms` vs. `973.0 ms`). `speech_start` also forces a fresh frame push so the screen is already in server KV context by the time you finish talking.
2. **Atomic multimodal `toolResponse`:** Pushing `realtimeInput.video` while the model is blocked on a `toolCall` leaves `IMAGE` tokens frozen and blinds multi-step chains to newly unlocked UI. Attaching the settled post-click screenshot inside `functionResponses[].parts` (`inlineData`) alongside structured UIA state (`foreground_window`, `focused_control`, `screen_updated`) lets multi-step chains see every state change immediately.
3. **Clean video + local UIA semantic snap:** Instead of drawing mutable Set-of-Mark `[1]`, `[2]` badges that blur at 264 tokens/frame and shift across frames, Glide streams raw pixels and snaps `[0..1000]` coordinates locally against a lock-free `ArcSwap<UiaSnapshot>` (`±48 px` radius with `>= 0.55` label similarity, plus `>= 0.85` foreground label fallback and optional `320×320` crop-zoom refinement for `<canvas>`/non-UIA surfaces).
4. **Silent Act Mode + Safety:** Outbound model audio is dropped by default during action turns so speaker output never triggers false mic VAD loops. Destructive actions (`Send`, `Delete`, `Pay`, `Shift+Delete`, `Alt+F4`, etc.) trigger a 2-second cancelable Direct2D HUD countdown, and UIPI elevated Administrator windows are detected cleanly instead of retried blindly.

---

## Benchmark Results: Latency & Token Usage

All measurements were taken on Windows (`1920×1080` Per-Monitor DPI v2 downscaled to `1280×720`) from a single host (`19.7 ms` TCP / `77.1 ms` TLS to `generativelanguage.googleapis.com`; `12.0 ms` TCP to `openrouter.ai`). Full logs are in [BENCHMARK_RESULTS.md](BENCHMARK_RESULTS.md) and [prototype/PROTOTYPE_RESULTS.md](prototype/PROTOTYPE_RESULTS.md).

### 1. Model & Transport Comparison (1280×720 UI Grounding)

| Backend & Model | Transport | Cold TTFT / Setup | Warm TTFT (to Action) | Total Time | Tokens / 720p Frame | Think Tokens | Raw Pixel Error |
|---|---|---|---|---|---|---|---|
| **`gemini-4-live`** *(primary)* | WebSocket (`BidiGenerateContent`) | 477.7 ms WS / 816.6 ms setup | **613.2 – 618.7 ms** | **613.5 – 619.2 ms** | **264 `IMAGE`** | 32 | **1.2 – 1.3 px** |
| **`gemini-3.8-live`** | WebSocket (`BidiGenerateContent`) | 459.6 ms WS / 1,464.0 ms setup | 717.2 – 797.8 ms | 718.1 – 798.3 ms | **264 `IMAGE`** | 53 – 159 | 1.2 – 1.3 px |
| **`gemini-3.5-flash-lite`** (`minimal`) | HTTPS SSE | 4,709.8 ms | 990.3 – 1,126.3 ms | 990.7 – 1,126.5 ms | 1,132 prompt total | None | **0.2 px** warm |
| **`gemini-3.1-flash-lite`** (`budget: 0`) | HTTPS SSE | 1,995.6 ms | 1,406.7 – 6,348.7 ms | 1,412.8 – 6,375.4 ms | 1,132 prompt total | None | 1.3 px |
| **`qwen/qwen3.8-omni-flash`** *(OpenRouter, reasoning off)* | HTTPS SSE | 2,523.9 ms | — | 2,755.3 ms | 945 – 975 prompt total | 0 *(40 default)* | **0.2 px** |

### 2. End-to-End Spoken Audio to Win32 Click (`gemini-4-live`, Zero Text Prompt)

Tested against realistic `105×30 px` labeled desktop controls on `1920×1080` using real spoken `16 kHz` mono PCM16 audio (`0` text prompt in `clientContent`).

#### Single-Step: `"Click the Export CSV button."` (`2.04 s` WAV)

| Metric | Client-Driven VAD (`activityEnd`) | Server Automatic VAD | Delta |
|---|---:|---:|---:|
| Trailing silence pumped | `0 ms` | `1,000 ms` | `-1,000 ms` |
| **Post-speech → `toolCall`** | **786.7 ms** | **973.0 ms** | **-186.3 ms** |
| Raw pixel error / Snapped error | `3.18 px` → **`0.00 px`** | `3.18 px` → **`0.00 px`** | In-box hit |
| Win32 `SendInput` + GUI confirm | **6.95 ms** | 1.33 ms | — |
| **Prompt tokens (`IMG` / `AUD` / `TXT`)** | **650** (`264` / `49` / `241`) | **664** (`264` / `55` / `246`) | `-14 tok` |
| Thoughts / Response tokens | `32` / `25` | `32` / `25` | — |

#### 3-Step Dynamic Chain: `"First click Run Diagnostics, then click Export CSV, and finally click Save Changes."` (`6.12 s` WAV)

`Export CSV` does not exist until `Run Diagnostics` is clicked; `Save Changes` does not exist until `Export CSV` is clicked. Verified with `contextWindowCompression.slidingWindow = true` and atomic multimodal `toolResponse`.

| Step | Target Control | Trigger Latency | Raw Error | Snapped Error (Mode) | GUI Confirm | `IMAGE` Tokens |
|---:|---|---:|---:|---|---:|---:|
| 1 | `Run Diagnostics` | **778.4 ms** *(post-speech)* | `2.36 px` | **`0.00 px`** (`local_magnetic`) | 19.50 ms | `264` |
| 2 | `Export CSV` *(unlocked)* | **1,128.3 ms** *(post-`toolResponse`)* | `349.74 px` | **`0.00 px`** (`global_uia_label`) | 18.07 ms | — |
| 3 | `Save Changes` *(unlocked)* | **620.0 ms** *(post-`toolResponse`)* | `8.84 px` | **`0.00 px`** (`local_magnetic`) | 18.55 ms | `396` |
| **Total** | **All 3 steps committed** | **2,989.9 ms** *(post-speech → Step 3 click)* | — | **3/3 exact hits** | — | **`462` final** |

- **Final 3-step session token usage:** `1,295` prompt tokens (`462` `IMAGE`, `151` `AUDIO`, `443` `TEXT`), `33` thinking tokens, `33` response tokens. `0 B` spoken audio emitted during or after the chain.

### 3. Local Pipeline Speedup (`1920×1080 → 1280×720`, Rust vs. Python)

| Stage | Python Prototype (GDI + NumPy + zlib) | Rust `glide-rs` (DXGI + SIMD + Fast PNG/JPEG) | Speedup |
|---|---:|---:|---:|
| Screen capture | `62.32 ms` | **`5.16 – 5.68 ms`** *(initial release)* | ~11× |
| Resize + PNG encode | `71.90 ms` (`61.46` + `10.44 ms`) | **`8.11 ms`** *(initial)* / `8.39 – 9.08 ms` PNG encode *(hardened)* | ~8–9× |
| **Full frame pipeline** | **`134.22 ms`** | **`13.27 ms`** *(PNG)* / `13.93 ms` resize+encode *(67.9 KB 4:2:0 JPEG)* | **10.1×** |
| Static desktop frame | Re-encoded every frame | `O(1)` cached reuse (`encode_or_cached`) | Skipped |

### 4. Estimated Cost Per Minute & Context Compounding

Baseline before context compounding: **1 FPS at `1280×720` + 30 s/min active speech + 30 short tool calls/min** (Silent Act Mode):

| Model | Mode | Tokens / 720p Frame | Raw Cost / Min | Raw Cost / Hr |
|---|---|---:|---:|---:|
| **`gemini-4-live` / `gemini-3.8-live`** | Full-duplex WebSocket | **264** *(measured)* | **~$0.023** | **~$1.39** *(AI Studio free tier available)* |
| `qwen3.8-omni-flash-realtime` | Full-duplex WebSocket | ~945 *(~360 at 450p)* | ~$0.014 *(~$0.006 at 450p)* | ~$0.86 *(~$0.38 at 450p)* |
| `gpt-realtime-2.1-mini` | Full-duplex WebSocket | ~765 | ~$0.046 | ~$2.78 |
| `gemini-3.5-flash-lite` | Turn-based (15 changed frames/min + local STT) | 1,132 *(measured)* | ~$0.0025 | ~$0.15 |
| `qwen3.8-omni-flash` | Turn-based (15 changed frames/min + local STT) | 945 – 975 *(measured)* | ~$0.0026 | ~$0.15 |

> Unpruned multi-minute live sessions compound historical context by `5×–10×`. Glide bounds this using DXGI dirty-rect gating (drops 60–80% of idle frames), Silero VAD audio gating, `contextWindowCompression.slidingWindow`, and idle warm-socket rotation (`600 s` in `WarmHandoverTransport`).

---

## Quick Start (Windows)

### Prerequisites

- **Windows 10/11 (x64)** with Rust (`x86_64-pc-windows-msvc` + MSVC build tools or `rust-lld` + Windows SDK)
- A **Gemini API key** exported as `GEMINI_API_KEY` (or stored in a gitignored `creds/gemini-api-key.txt`)

### Build & Verify

```powershell
cd glide-rs

# Run offline unit & loopback integration tests (41 tests, no API key needed)
cargo test

# Build release binary
cargo build --release

# Verify DPI v2, DXGI output, WASAPI mic, Silero VAD ONNX, and capture-excluded HUD
.\target\release\glide-rs.exe doctor
```

### Run Glide

```powershell
$env:GEMINI_API_KEY = "your-gemini-api-key"

# Default: launches the live voice + DXGI + UIA + Direct2D HUD closed-loop harness
.\target\release\glide-rs.exe

# Dry run (runs full perception, VAD, WebSocket, grounding & risk gate without clicking)
.\target\release\glide-rs.exe run --dry-run

# Deterministic replay using a 16 kHz mono WAV file
.\target\release\glide-rs.exe run --wav ..\prototype\instruction.wav --max-turns 1

# Opt in to physical mouse/Esc takeover kill-switch hooks, or disable the HUD
.\target\release\glide-rs.exe run --enable-kill-switch
.\target\release\glide-rs.exe run --no-hud
```

### Diagnostic & Utility Subcommands

```powershell
# Benchmark local DXGI capture + 1280x720 resize + PNG/JPEG encode
.\target\release\glide-rs.exe bench --frames 30 --format png

# Inspect foreground UIA controls and test guarded semantic snap
.\target\release\glide-rs.exe uia --x 536 --y 383 --label "Export CSV"

# Preview the capture-excluded Direct2D HUD and 2s risk countdown
.\target\release\glide-rs.exe hud --seconds 2 --demo-risk

# Test WH_MOUSE_LL / WH_KEYBOARD_LL physical kill-switch hooks
.\target\release\glide-rs.exe watch-kill-switch --seconds 10
```

Voice control built into the harness prompt: say **"stop" / "cancel" / "abort"** to cancel execution, or **"bye" / "close" / "exit"** to close the harness cleanly.

---

## Repository Layout

```text
.
├── glide-rs/                       # Native Rust Windows harness (single Cargo binary crate)
│   ├── Cargo.toml
│   ├── assets/silero_vad.onnx      # Silero VAD v5 ONNX model (2.2 MB)
│   └── src/
│       ├── main.rs                 # CLI (`run`, `doctor`, `bench`, `uia`, `hud`, `act`) & loop
│       ├── core.rs                 # Shared types, DPI coordinate math, Base64, key resolution
│       ├── capture.rs              # DXGI Desktop Duplication + dirty rects + SIMD resize/encode
│       ├── audio.rs                # cpal WASAPI 16 kHz capture + Silero VAD (ort) + ringbuf
│       ├── uia.rs                  # COM STA UIA worker + ArcSwap snapshot + semantic snap + crop-zoom
│       ├── transport.rs            # ModelTransport trait: GeminiLive, WarmHandover, FlashLite
│       ├── executor.rs             # Win32 SendInput + UIPI check + Layer 3 post-action settle
│       ├── safety.rs               # Physical kill-switch hooks + 0 ms Local Risk Gate countdown
│       └── overlay.rs              # Direct2D / DirectWrite click-through HUD (WDA_EXCLUDEFROMCAPTURE)
├── prototype/                      # Python Win32 spoken-audio single-step & 3-step prototypes
│   ├── audio_click_proto.py
│   ├── chained_audio_proto.py
│   ├── instruction.wav             # Synthesized 16 kHz test clip (used by `cargo test`)
│   ├── chained_instruction.wav     # Synthesized 16 kHz 3-step test clip
│   └── PROTOTYPE_RESULTS.md        # Detailed spoken-audio trial logs
├── ARCHITECTURE_WINDOWS.md         # Full architecture specification & protocol findings
├── BENCHMARK_RESULTS.md            # Network RTT, latency, token density, and cost audit
├── TODO.md                         # Phase 0–4 build roadmap & verification status
├── reports/                        # Background research on realtime computer-use speed
└── research_notes/                 # Source notes behind the speed & architecture analysis
```
