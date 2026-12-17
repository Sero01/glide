# Windows Skydive-Style Harness Architecture (`skydive-rs` + `gemini-4-live`)

This document defines the end-to-end architecture for a single-binary Windows computer-use harness written in Rust, designed to pair **`gemini-4-live`** (`BidiGenerateContent` WebSocket) with client-driven Silero VAD, atomic multimodal `toolResponse` state updates, and local Windows UI Automation (UIA) grounding so the harness hits real desktop targets at sub-second post-speech latency.

---

## 1. API Transport Architecture (`ModelTransport` Trait)

All perception, audio, UIA grounding, execution, and safety modules sit behind a single `ModelTransport` trait. Based on empirical benchmarks from this host ([BENCHMARK_RESULTS.md](BENCHMARK_RESULTS.md) and [PROTOTYPE_RESULTS.md](prototype/PROTOTYPE_RESULTS.md)), **`GeminiLiveTransport` (`models/gemini-4-live`)** is the primary live transport.

| Dimension | `GeminiLiveTransport` (Primary — `models/gemini-4-live`) | `GeminiFlashLiteTransport` (Secondary — `gemini-3.5-flash-lite`) | `OpenRouterStreamTransport` (Secondary — `qwen/qwen3.8-omni-flash`) | `DashScopeRealtimeTransport` (Deferred — `qwen3.8-omni-flash-realtime`) |
|---|---|---|---|---|
| **Protocol** | Full-duplex WebSocket (`BidiGenerateContent` `v1beta`) | HTTPS SSE (`streamGenerateContent?alt=sse`) | HTTPS SSE (`POST /api/v1/chat/completions`) | WebSocket (`dashscope-intl.aliyuncs.com`) |
| **Network RTT (This Host)** | **19.7 ms TCP** / 77.1 ms TLS | **19.7 ms TCP** / 77.1 ms TLS | 12.0 ms TCP (proxies upstream to Alibaba) | 49.8 ms TCP / 122.9 ms TLS (SG) |
| **Tokens / 720p Frame** | **264 `IMAGE` tokens** (measured) | 1,132 prompt total | 945–975 prompt total | ~945 *(est.)* |
| **Spoken Audio Rate** | **~24 `AUDIO` tokens/sec** (`49`–`55` for `2.04 s`) | Local STT required | Turn-based WAV (`input_audio`) | Streaming 16 kHz PCM16 |
| **Measured Latency** | **613–787 ms** (post-speech to `toolCall`) | **990–1,126 ms** warm TTFT (`thinkingLevel: "minimal"`) | **2,450–2,524 ms** TTFT (reasoning off) | Untested (India signup blocked) |
| **Best Role** | **Primary live watch-listen-act loop** | Fast static turn fallback / crop-zoom refinement | Ultra-cheap (`$0.00017`/frame) evals & fallback | Future optional backend behind trait |

### Key `GeminiLiveTransport` Protocol Configuration

1. **Client-Driven VAD (`automaticActivityDetection.disabled = true`):**
   - Local Silero VAD (`ort`) sends `realtimeInput.activityStart` on `speech_start`, streams `40 ms` (`16 kHz` mono PCM16) chunks during speech, and sends `realtimeInput.activityEnd` immediately on local end-of-speech.
   - Empirically avoids Gemini's server-VAD trailing silence penalty (**`786.7 ms`** vs **`973.0 ms`** post-speech-to-`toolCall`, saving **`186.3 ms`** per voice turn).
2. **Continuous Context Compression + Warm Handover:**
   - Configure `contextWindowCompression: { "slidingWindow": {} }` in `setup` (empirically verified `supported = True` on `models/gemini-4-live`), allowing old video frames to roll off smoothly without breaking long sessions.
   - If cost limits or session caps require periodic resets, pre-warm Socket B during VAD silence with a compact state summary before retiring Socket A so there is zero `~520 ms` connect/setup dead air.
3. **`responseModalities: ["AUDIO"]` Tool-Call Behavior:**
   - `gemini-4-live` rejects `["TEXT"]` with WebSocket close `1007`. With `["AUDIO"]` + `functionDeclarations`, action turns emit `toolCall` JSON directly without speaking beforehand (`pre_tool_audio_bytes = 0`).

---

## 2. End-to-End Closed-Loop Flow

```mermaid
flowchart LR
    subgraph Capture["Local Capture (Zero-Copy / Sub-10 ms)"]
        DXGI["DXGI Desktop Duplication\n(Dirty Rects, 2-6 ms)"]
        UIA["Background UIA STA Worker\n(ArcSwap Snapshot, 15-35 ms)"]
        MIC["WASAPI Mic (cpal)\n+ Silero VAD (ort, <1 ms)"]
    end

    subgraph Prep["Clean Frame & VAD Coordinator"]
        DIFF["Delta Gate + Heartbeat\n(Force Push on VAD speech_start)"]
        ENC["Downscale 1280x720\n+ Fast JPEG/PNG"]
    end

    subgraph Cloud["ModelTransport Trait"]
        GEM["GeminiLiveTransport\n(gemini-4-live BidiGenerateContent)"]
        SEC["Secondary Backends\n(3.5-flash-lite / OpenRouter)"]
    end

    subgraph Exec["Closed-Loop Grounding, Safety & Execution"]
        PARSE["ToolCall Dispatcher"]
        SNAP["Layer 1: DPI v2 + Guarded UIA Snap\n(>=0.55 Sim + Global Label Fallback)"]
        REFINE["Layer 2: 320x320 Crop-Zoom\n(Non-UIA Canvas Fallback)"]
        SAFE["Safety Gate & Kill Switch\n(WH_MOUSE_LL / Voice Barge-In)"]
        INJ["Win32 SendInput\n+ Direct2D Overlay (WDA_EXCLUDEFROMCAPTURE)"]
        SETTLE["Layer 3: Post-Action Visual Settle\n(Dirty-Rect Quiesce + Fresh Frame)"]
    end

    DXGI --> DIFF --> ENC --> GEM
    DXGI --> ENC --> SEC
    MIC -->|"speech_start forces frame push"| DIFF
    MIC -->|"activityStart / 40ms PCM / activityEnd"| GEM
    GEM -->|"toolCall(x, y, label, type)"| PARSE
    PARSE --> SNAP --> SAFE --> INJ
    UIA --> SNAP
    SNAP -.->|"No UIA node & precision=high"| REFINE --> SAFE
    INJ --> SETTLE
    DXGI -.->|"Dirty-rect / UIA delta settle"| SETTLE
    SETTLE -->|"Atomic toolResponse (parts: fresh PNG + UIA state)"| GEM
```

### Critical Closed-Loop Findings (Validated Empirically)

1. **Push Fresh Frame on VAD `speech_start`:** If the delta gate idled on a static desktop (or the user Alt-Tabbed just before speaking), Silero VAD `speech_start` immediately forces a fresh `1280x720` frame push over `realtimeInput.video`. Because speech takes `~1.5–2.5 s` to utter, that frame settles into server KV context before `activityEnd` fires, eliminating Turn 1 stale-context misses at zero extra latency.
2. **Atomic Multimodal `toolResponse` for Multi-Step Chains:** Our 3-step chained prototype proved that `realtimeInput.video` frames sent *while the model is suspended on a blocking `toolCall`* are NOT reliably injected into the pending turn (`IMAGE` stayed frozen at `264` tokens across Steps 2 and 3, causing the model to miss newly unlocked controls). Delivering the post-click screenshot **atomically inside `functionResponses[].parts` (`inlineData`)** alongside structured UIA state (`foreground_window`, `focused_control`, `ui_status`, `screen_updated`) solved this cleanly (`multimodal_tool_response_supported = True`, `IMAGE` tokens progressed `264 -> 396 -> 462`, and Step 3 hit `8.84 px` raw error on the newly unlocked button without any `250 ms` artificial video-settle sleep).
3. **Why One Native Rust Binary (`<15 ms` Local Loop Overhead):** The Python prototype spent `~115–134 ms` per frame on CPU GDI `BitBlt` + `GetDIBits` + NumPy resize + `zlib` PNG. Moving capture to GPU `DXGI Desktop Duplication` (`~2–6 ms`), fast JPEG (`turbojpeg` / `zune-jpeg`, `~3–5 ms`), and `ort` Silero VAD (`<1 ms`) cuts local frame overhead by >10x, which compounds directly across multi-step chains.

---

## 3. Clean-Video + 3-Layer Grounding & Verification Engine

### Why Clean Video Replaces Mutable In-Memory Set-of-Mark

Earlier notes proposed stamping `[1]`, `[2]`, `[14]` badges onto every outbound frame. On `gemini-4-live`, that hurts both reliability and token dynamics:
- At `264` `IMAGE` tokens per `1280x720` frame, `10 px` numeric badges crowd and blur over dense browser tabs or IDE toolbars.
- Scrolling or hovering shifts UIA indices (`[14]` on frame `t` becomes `[19]` on frame `t+1`), poisoning temporal grounding across sliding-window video frames, while injecting text legends via `clientContent` disrupts live audio turns.

Instead, the harness streams **clean, unmodified pixels**, declares `click(x, y, target_label, control_type)` in the tool schema, and resolves exact geometry locally on Windows:

### Layer 1: Per-Monitor DPI v2 + Async UIA Cache + Guarded Semantic Snap
1. **Strict Per-Monitor DPI v2 (`DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`):** Normalized `[0..1000]` coordinates map directly onto the target monitor's physical `MONITORINFOEX` bounds, preventing systematic offsets under `125%`/`150%`/`200%` display scaling.
2. **Background COM STA UIA Worker (`ArcSwap<UiaSnapshot>`):** A dedicated STA thread maintains an indexed snapshot of interactive controls (`Button`, `Edit`, `MenuItem`, `TabItem`, `Hyperlink`, `ListItem`, `ComboBox`, `CheckBox`) in the foreground window. Click-time lookups read the lock-free snapshot (or run bounded `ElementFromPoint` with a **hard `15 ms` timeout** so sluggish Electron/Chromium COM providers never stall the executor).
3. **Guarded Semantic Magnetic Snap + Global UIA Label Fallback:**
   - Search cached foreground controls within `±48 px` of `(raw_px, raw_py)`.
   - **Similarity Gate (`MIN_SNAP_SIMILARITY >= 0.55`):** Never snap onto an adjacent button whose label mismatches `target_label` (e.g., preventing a `0.27` similarity mis-snap onto `"Sync Cloud"` when `target_label` is `"Save Changes"`).
   - **Unique Foreground UIA Label Fallback (`>= 0.85`):** If no local control passes the `±48 px` gate and `target_label` matches a foreground UIA control at `>= 0.85` similarity, snap cleanly to that control's center (breaking ties by distance). Our 3-step prototype directly validated this when Step 2 (`Export CSV`) drifted `349.7 px` raw and `global_uia_label` recovered a `0.00 px` click.

### Layer 2: Native-Resolution `320x320` Crop-Zoom Refinement (Non-UIA Fallback)
For surfaces without useful UIA nodes (HTML5 `<canvas>`, Figma, PDFs, games, remote desktops):
- When Layer 1 finds no matching UIA control and either `precision = high` or Layer 3 reports `no_effect`, slice a **native-resolution `320x320` DXGI crop** around `(raw_px, raw_py)`, overlay a crisp `10x10` labeled micro-grid, and run a fast single-turn refinement call (`gemini-3.5-flash-lite` or OpenRouter `qwen3.8-omni-flash`) before injecting the click.

### Layer 3: Post-Action Visual Settle & Self-Healing Verification
Right after `SendInput` executes a click, the executor runs a **Post-Action Visual Settle Gate** (`50 ms` minimum paint settle, up to `250–350 ms` adaptive cap):
1. Watches **DXGI dirty rects** intersecting a `120x120` region around the click (or window-level repaint quiescence) and **UIA focus/window deltas**.
2. Captures the settled post-click frame and returns it **inside `toolResponse.functionResponses[].parts`** along with structured metadata:
   - On change: `{ "status": "ok", "clicked": label, "foreground_window": title, "focused_control": name, "screen_updated": true }`
   - On zero visual + zero UIA change: `{ "status": "no_effect", "nearest_elements": [...] }` so the model self-corrects instead of typing into an unfocused window.

---

## 4. Audio Output Policy, Barge-In & Safety Arbitrator

### Silent Act Mode (Mandatory Client-Side Audio Suppression)
- Even with explicit instructions to stay silent, `gemini-4-live` emitted **`180,480` bytes (~3.76 s at 24 kHz PCM16)** of spoken confirmation after `toolResponse` in one of our 3-step prototype runs.
- **Policy:** Run in **Silent Act Mode** by default—client drops outbound `serverContent.modelTurn.parts[].inlineData` audio PCM so speaker playback never leaks back into the microphone and triggers false Silero VAD loops. In explicit **Guide / Q&A Mode**, play outbound audio with local mic VAD ducking/echo suppression enabled.

### Instant Physical Takeover & Voice Barge-In
- **Physical Kill Switch (`<5 ms`):** A dedicated `WH_MOUSE_LL` + `WH_KEYBOARD_LL` hook thread ignores injected events (`LLMHF_INJECTED` / `LLKHF_INJECTED`). Any **physical** mouse delta `> 30 px` or **double-tap `Esc`** trips an `AtomicBool` kill switch, cancels pending local actions, and pauses the session.
- **Voice Barge-In:** If Silero VAD triggers `speech_start` while a multi-step action or post-action settle is in flight, abort pending queued actions immediately and stream the user's redirect.
- **Local Risk Gate (`0 ms`):** Actions whose UIA `Name` / `target_hint` matches high-impact verbs (`Send`, `Delete`, `Remove`, `Purchase`, `Pay`, `Submit order`, `Confirm`) or destructive hotkeys (`Shift+Delete`, `Alt+F4`) trigger a 2-second cancelable HUD countdown before `SendInput` fires.

---

## 5. Windows OS Hardening

1. **UIPI & Secure Desktop Recovery:**
   - Standard-privilege processes receive `SendInput == 0` (`ERROR_ACCESS_DENIED`, observed in sandbox tests as `err=5`) over elevated Administrator windows (Task Manager, Admin Terminal, UAC). Check `SendInput` return counts explicitly and emit `{ "status": "blocked_elevated_window" }` instead of retrying blindly. (Production builds may optionally sign with `uiAccess="true"` or offer an elevated helper.)
   - UAC prompts, lock screens, and display mode switches invalidate `IDXGIOutputDuplication` with `DXGI_ERROR_ACCESS_LOST`; wrap frame acquisition in automatic adapter/duplication re-init with exponential backoff.
2. **Overlay Self-Capture Exclusion:**
   - The transparent Direct2D topmost HUD (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST`) must call `SetWindowDisplayAffinity(overlay_hwnd, WDA_EXCLUDEFROMCAPTURE)` so target highlight boxes and status pills are visible to the user but invisible to DXGI screen capture.
3. **Hybrid Text Input (`KEYEVENTF_UNICODE` + Clipboard):**
   - Short strings (`<= 15` chars) and key chords inject via `SendInput` (`KEYEVENTF_UNICODE` / `KEYEVENTF_SCANCODE`). Longer text saves the current clipboard, writes UTF-16 text, fires `Ctrl+V`, waits `30 ms`, and restores the previous clipboard.

---

## 6. Pragmatic Single-Crate Rust Layout (`skydive-rs`)

Start with a **single Cargo binary crate** using clean internal modules rather than splitting 9 workspace crates upfront (avoiding cross-crate Win32 handle/COM marshaling friction until interfaces stabilize):

```text
skydive-rs/
├── Cargo.toml
├── assets/
│   └── silero_vad.onnx
└── src/
    ├── main.rs            # CLI entrypoint (`run`, `bench`) + Tokio orchestration loop
    ├── core.rs            # Shared types: Frame, UiElement, Action, Telemetry, Config
    ├── capture.rs         # DXGI Desktop Duplication + dirty rects + JPEG/PNG encode
    ├── audio.rs           # cpal WASAPI 16 kHz PCM + Silero VAD (ort) + pre-roll ringbuf
    ├── uia.rs             # COM STA UIA worker + ArcSwap snapshot + guarded magnetic snap
    ├── transport.rs       # ModelTransport trait: GeminiLive, FlashLiteSSE, OpenRouterSSE
    ├── executor.rs        # ToolCall dispatcher + SendInput + Post-Action Visual Settle Gate
    ├── safety.rs          # WH_MOUSE_LL / WH_KEYBOARD_LL kill switch + 0ms risk gate
    └── overlay.rs         # Direct2D click-through HUD + WDA_EXCLUDEFROMCAPTURE
```

### Key Dependencies
- **Win32 / DXGI / UIA / Direct2D:** `windows` (`Win32_Graphics_Dxgi`, `Win32_Graphics_Direct3D11`, `Win32_Graphics_Direct2D`, `Win32_UI_Accessibility`, `Win32_UI_Input_KeyboardAndMouse`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_HiDpi`)
- **Async & Networking:** `tokio`, `tokio-tungstenite` (`rustls-tls-webpki-roots`), `reqwest`, `serde`, `serde_json`
- **Image / Audio / Concurrency:** `zune-jpeg` (or `turbojpeg`), `cpal`, `ort`, `ringbuf`, `arc-swap`

---

## 7. Consolidated Empirical Benchmarks (Measured 2026-12-16)

Full logs: [BENCHMARK_RESULTS.md](BENCHMARK_RESULTS.md) and [PROTOTYPE_RESULTS.md](prototype/PROTOTYPE_RESULTS.md).

### Transport & Single-Step Spoken-Audio Timing (`gemini-4-live`, `1920x1080` Desktop -> `1280x720` PNG)
- **Single-step spoken WAV (`"Click the Export CSV button."`, `2.04 s`, zero text prompt):**
  - **Client-driven Silero VAD (`activityEnd`):** **`786.7 ms`** post-speech-to-`toolCall`, `49` `AUDIO` + `264` `IMAGE` tokens, **`3.18 px`** raw error (`105x30` button hit), **`0.00 px`** snapped, **`6.95 ms`** Win32 `SendInput` GUI confirm.
  - **Server automatic VAD:** **`973.0 ms`** post-speech-to-`toolCall` (`+186.3 ms` trailing silence penalty).
- **3-step dynamic chained spoken WAV (`"First click Run Diagnostics, then click Export CSV, and finally click Save Changes."`, `6.12 s`, zero text prompt):**
  - `contextWindowCompression.slidingWindow`: **`True`** | Multimodal `functionResponses[].parts`: **`True`** (`IMAGE` tokens `264 -> 396 -> 462`).
  - Step 1 (`Run Diagnostics`): **`778.4 ms`** post-speech (`2.36 px` raw -> **`0.00 px`** `local_magnetic`).
  - Step 2 (`Export CSV`, dynamically unlocked after Step 1): **`1,128.3 ms`** post-`toolResponse` (`349.74 px` raw -> **`0.00 px`** via `global_uia_label` fallback).
  - Step 3 (`Save Changes`, dynamically unlocked after Step 2): **`620.0 ms`** post-`toolResponse` (**`8.84 px`** raw -> **`0.00 px`** `local_magnetic`).
  - End-to-end post-speech to Step 3 GUI click confirmed: **`2,989.9 ms`** (including Python `~125 ms/frame` GDI+PNG overhead that drops to `<10 ms/frame` in Rust DXGI+JPEG).
- **Local Toolchain & Phase 1–4 Status:** `rustc 1.100.1` / `cargo 1.100.1` (`x86_64-pc-windows-msvc`) installed with bundled `rust-lld.exe` + Microsoft x64 CRT & Windows 11 SDK `.lib`s (`xwin`) and `assets/silero_vad.onnx`. Release benchmarks on this host (`1920x1080 -> 1280x720`): initial Phase 1 DXGI capture **`5.16–5.68 ms`**, resize + fast PNG **`8.11 ms`** (**`13.27 ms`** full pipeline, **10.1x** faster than Python's `134.22 ms`), resize + 4:2:0 JPEG **`13.93 ms`** (`67.9 KB`); Phase 1/2 hardened PNG default (`use_alpha(false)`, `encode_or_cached`, post-`AcquireNextFrame` timing) measured **`8.39–9.08 ms`** PNG encode and **`12.72–12.77 ms`** resize (`17.36–18.07 ms` active-desktop copy/map, `3/20` static cache hits). Phase 2 COM STA UIA worker + `±48 px` Guarded Semantic Magnetic Snap (`>= 0.55` / `>= 0.85` global fallback) + `320x320` micro-grid crop-zoom refiner (`GeminiFlashLiteRefiner`) verified with live `skydive-rs uia` inspection (`116` interactive controls on foreground Electron window in `941.9–1141.5 ms` isolated off the `15 ms` click-time lookup path). Phase 3 completed `MicCaptureGuard` + `SileroVadProcessor` (`ort` `2.0.0-rc.15`, `64`-sample rolling context, `4,096`-sample pre-roll ringbuf), `GeminiLiveTransport` + `WarmHandoverTransport` (`600 s` rotation window + `latest_frame` sync on `send_tool_feedback`) + `GeminiFlashLiteTransport`, adaptive UIA poll backoff (`120–1000 ms`, `1200 ms` `fresh_snapshot` cache), Layer 3 `settle_post_action` (`frame_has_meaningful_visual_change` filtering ROI or `>= 2,500 px^2` updates), voice barge-in cancellation of stale `ToolCall`s (`interrupted_by_voice_barge_in`), and `skydive-rs run`. Phase 4 completed the Direct2D (`ID2D1DCRenderTarget` + top-down 32-bpp premultiplied BGRA DIB + `UpdateLayeredWindow(ULW_ALPHA)`) + DirectWrite (`Segoe UI`) click-through topmost HUD (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, `SW_SHOWNOACTIVATE`) verified with `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, rendering the status pill, padded pre-click target highlight box, and `2.0 s` cancelable Local Risk Gate countdown (`run_cancelable_risk_countdown` polling physical kill-switch + voice `barge_in` at `40 ms` slices) wired into `Win32Executor` and `skydive-rs` CLI (`hud`, `run --no-hud`, `doctor`), passing **`41/41`** offline unit/loopback integration tests (`0` compiler/manifest warnings) with clean `--release` build, `doctor` (`WDA_EXCLUDEFROMCAPTURE=true`), and `hud --seconds 1 --demo-risk`.
