# Skydive Windows Harness — Live Benchmark & Cost Audit

Measured on **2026-12-16** from the local Windows host (IST `+05:30`). This file captures every empirical network, latency, token-density, grounding-accuracy, protocol, and pricing check run against OpenRouter (`qwen/qwen3.8-omni-flash`) and Google Gemini (`gemini-4-live`, `gemini-3.8-live`, `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, `gemini-3.8-flash`).

---

## 1. Test Setup & Methodology

- **Host environment:** Windows, Python `3.12.10` (stdlib `http.client`, `urllib`, `socket`/`ssl` RFC 6455 WebSocket client).
- **Local Rust toolchain check:** `rustc` and `cargo` are not installed on this machine (`None`).
- **Synthetic 1280x720 desktop UI test frame:** Pure-Python RGB PNG (`5,744` bytes; Pillow/`PIL` not installed, so boxes had color fills without text labels):
  - **Green target button:** `(860, 480)` to `(1060, 540)` — true center `(960, 510)` px, normalized `(750, 708)` on `[0..1000]`.
  - **Red button:** `(680, 480)` to `(820, 540)` — true center `(750, 510)` px, normalized `(586, 708)` on `[0..1000]`.
- **Audio test payload:** 16-bit PCM mono at `16 kHz` (0.5 s WAV for OpenRouter HTTP test; 0.3 s raw PCM16 for Gemini Live WebSocket test).
- **Keys used:** Local OpenRouter API key and Gemini free-tier API key (`GEMINI_API_KEY` / local `creds/` file; neither key is recorded here).

---

## 2. Direct Network RTT (TCP & TLS Handshake)

Minimum of 3 direct socket + TLS handshakes from this host:

| Host | TCP RTT | TLS Handshake Total | Notes |
|---|---|---|---|
| `openrouter.ai` | **12.0 ms** | **46.9 ms** | Local Cloudflare edge; inference still proxies upstream to `provider: Alibaba` |
| `generativelanguage.googleapis.com` | **19.7 ms** | **77.1 ms** | Closest direct inference endpoint (~2.5x lower TCP RTT than DashScope SG) |
| `dashscope-intl.aliyuncs.com` | **49.8 ms** | **122.9 ms** | Singapore (`ap-southeast-1`); one-time handshake cost on a persistent WebSocket |

---

## 3. Master Side-by-Side Inference Benchmark

All coordinate tests used the same synthetic 1280x720 desktop UI PNG unless noted.

| Backend & Model | Transport | Cold TTFT / Setup | Warm TTFT (to Action) | Total Time | Tokens / 720p Frame | Think / Reasoning Tokens | Pixel Error | Hit Target? |
|---|---|---|---|---|---|---|---|---|
| **`gemini-4-live`** (Native Free Tier) | WebSocket (`BidiGenerateContent`) | 477.7 ms WS / 816.6 ms setup | **613.2 – 618.7 ms** | **613.5 – 619.2 ms** | **264** `IMAGE` | **32** | **1.2 – 1.3 px** | **Yes** (Turns 2 & 3) |
| **`gemini-3.8-live`** (Native Free Tier) | WebSocket (`BidiGenerateContent`) | 459.6 ms WS / 1,464.0 ms setup | **717.2 – 797.8 ms** | **718.1 – 798.3 ms** | **264** `IMAGE` | 53 – 159 | **1.2 – 1.3 px** | **Yes** (Turns 2 & 3) |
| **`gemini-3.5-flash-lite`** (`thinkingLevel: "minimal"`) | HTTPS SSE (`streamGenerateContent`) | 4,709.8 ms | **990.3 – 1,126.3 ms** | **990.7 – 1,126.5 ms** | 1,132 prompt total | `None` | **0.2 px** warm (1.6 px cold) | **Yes** |
| **`gemini-3.1-flash-lite`** (`thinkingBudget: 0`) | HTTPS SSE (`streamGenerateContent`) | 1,995.6 ms | 1,406.7 – 6,348.7 ms | 1,412.8 – 6,375.4 ms | 1,132 prompt total | `None` | **1.3 px** | **Yes** |
| **`gemini-3.8-flash`** | HTTPS SSE (`streamGenerateContent`) | Timed out at 30 s | — | — | — | — | — | — |
| **`qwen/qwen3.8-omni-flash`** (OpenRouter, default) | HTTPS SSE (`chat/completions`) | 2,450.2 ms | — | 2,705.7 ms | 975 prompt total | 40 | **0.2 px** | **Yes** |
| **`qwen/qwen3.8-omni-flash`** (OpenRouter, `reasoning: disabled`) | HTTPS SSE (`chat/completions`) | 2,523.9 ms | — | 2,755.3 ms | — | **0** | **0.2 px** | **Yes** |

---

## 4. Detailed Per-Backend Test Logs

### 4.1 OpenRouter (`qwen/qwen3.8-omni-flash`)

- **Model metadata from `/api/v1/models`:**
  - ID: `qwen/qwen3.8-omni-flash`
  - Modality: `text+image+audio+video->text`
  - Context length: `1,000,000`
  - Pricing: `$0.15 / 1M` prompt, `$0.47 / 1M` completion, `$0.016 / 1M` cache read
- **Test 1 — Raw pixel grounding (default reasoning):**
  - `ttft_ms`: **2,450.2 ms**, `total_ms`: **2,705.7 ms**, `provider`: `Alibaba`
  - Output: `{"x": 750, "y": 708}` -> `(960.0, 509.8)` px vs true `(960, 510)` -> **0.2 px error (Hit)**
  - Usage: `975` prompt tokens, `60` completion tokens (`40` reasoning tokens), total cost **`$0.00017445`**
- **Test 1b — Raw pixel grounding (`reasoning: { enabled: false }`):**
  - `ttft_ms`: **2,523.9 ms**, `total_ms`: **2,755.3 ms**, `reasoning_tokens`: **`0`**
  - Output: `{"x":750,"y":708}` -> **0.2 px error (Hit)**
  - **Finding:** Disabling reasoning eliminated all 40 reasoning tokens without losing accuracy, yet TTFT stayed at **2.52 s** because the bottleneck is OpenRouter's HTTP proxy plus non-realtime turn prefill. (A second keep-alive request in `http.client` threw `ResponseNotReady` due to script state, so warm OpenRouter keep-alive was not isolated separately.)
- **Test 2 — Set-of-Mark ID prompt (without PIL badges drawn):**
  - `ttft_ms`: **5,390.4 ms**, `total_ms`: **5,396.5 ms**, `reasoning_tokens`: `40`, output `{"id": 4}` (not scored as a badge failure because `PIL` was absent and no numeric badges were rendered on the PNG).
- **Test 3 — Combined WAV Audio + PNG Image:**
  - `ttft_ms`: **2,988.0 ms**, `total_ms`: **3,120.9 ms**, `prompt_tokens`: `945`, `completion_tokens`: `62` (`40` reasoning), cost **`$0.00017089`**.
  - Accepted both `input_audio` (WAV) and `image_url` (PNG) in one request with HTTP 200. (Its response named the button `"Confirm"` only because the synthetic PNG lacked text labels without `PIL`.)

### 4.2 Google Gemini Native HTTPS SSE (`streamGenerateContent?alt=sse`)

- **`gemini-3.5-flash-lite`:**
  - `thinkingBudget: 0` failed with **HTTP 400** (`INVALID_ARGUMENT`).
  - `thinkingLevel: "minimal"` succeeded on all 3 calls (`promptTokenCount=1132`, `thoughtsTokenCount=None`):
    - Cold: **4,709.8 ms** TTFT / **4,710.0 ms** total, output `{"x":749, "y":707}` -> `(958.7, 509.0)` px (**1.6 px error, Hit**)
    - Warm #1: **1,126.3 ms** TTFT / **1,126.5 ms** total, output `{"x": 750, "y": 708}` -> `(960.0, 509.8)` px (**0.2 px error, Hit**)
    - Warm #2: **990.3 ms** TTFT / **990.7 ms** total, output `{"x": 750, "y": 708}` -> `(960.0, 509.8)` px (**0.2 px error, Hit**)
- **`gemini-3.1-flash-lite` (`thinkingBudget: 0`, `promptTokenCount=1132`):**
  - Cold: **1,995.6 ms** TTFT / **1,995.8 ms** total, output `{"x": 749, "y": 708}` (**1.3 px error, Hit**)
  - Warm #1: **6,348.7 ms** TTFT / **6,375.4 ms** total (**1.3 px error, Hit** — high tail spike)
  - Warm #2: **1,406.7 ms** TTFT / **1,412.8 ms** total (**1.3 px error, Hit**)
- **`gemini-3.8-flash`:** Timed out at 30 s (`The read operation timed out`).

### 4.3 Google Gemini Live WebSocket (`GenerativeService.BidiGenerateContent`)

Endpoint: `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent`

- **`gemini-4-live`:**
  - `responseModalities: ["TEXT"]` rejected with WS close `1007`.
  - `responseModalities: ["AUDIO"]` connected in **477.7 ms**, `setupComplete` in **816.6 ms**:
    - **Turn 1 (green box, 0 ms settle gap after `realtimeInput.video`):** `292.0 ms` to `click`, `args=(500,500)` -> **353.4 px error (Miss)**. `usageMetadata` showed `promptTokenCount=205` (`TEXT: 140`, **no `IMAGE` entry**), confirming the turn executed before the frame entered context.
    - **Turn 2 (warm red box):** **618.7 ms** TTFT / **619.2 ms** total, `args=(585,708)` -> `(748.8, 509.8)` px vs `(750, 510)` -> **1.2 px error (Hit)**, `audioB64=0`. Usage: `promptTokenCount=544` (`TEXT: 168`, `IMAGE: 264`), `responseTokenCount=16`, `thoughtsTokenCount=32`.
    - **Turn 3 (0.3 s PCM16 audio + image, green box):** **613.2 ms** TTFT / **613.5 ms** total, `args=(749,708)` -> `(958.7, 509.8)` px vs `(960, 510)` -> **1.3 px error (Hit)**, `audioB64=0`. Usage: `promptTokenCount=593` (`TEXT: 191`, `IMAGE: 264`), `responseTokenCount=16`, `thoughtsTokenCount=32`.
- **`gemini-3.8-live`:**
  - `responseModalities: ["TEXT"]` rejected with WS close `1007`.
  - `responseModalities: ["AUDIO"]` connected in **459.6 ms**, `setupComplete` in **1,464.0 ms**:
    - **Turn 1 (0 ms settle gap):** `561.7 ms`, `args=(234,149)` -> **773.6 px error (Miss)** (`TEXT: 404`, `AUDIO: 222`, no `IMAGE` entry).
    - **Turn 2 (warm red box):** **717.2 ms** TTFT / **718.1 ms** total, `args=(585,708)` -> **1.2 px error (Hit)**, `audioB64=0`. Usage: `promptTokenCount=1087` (`TEXT: 484`, `AUDIO: 222`, `IMAGE: 264`), `thoughtsTokenCount=159`.
    - **Turn 3 (audio + image, green box):** **797.8 ms** TTFT / **798.3 ms** total, `args=(749,708)` -> **1.3 px error (Hit)**, `audioB64=0`. Usage: `promptTokenCount=1136` (`TEXT: 507`, `AUDIO: 222`, `IMAGE: 264`), `thoughtsTokenCount=53`.

### 4.4 Alibaba Cloud DashScope (`qwen3.8-omni-flash-realtime`)

- **Status: Untested directly.** Alibaba Cloud signup failed because the country dropdown omitted India, blocking creation of a native DashScope API key.
- **Note on prior latency citations:** The ~400 ms TTFT figure sometimes cited for Singapore DashScope comes from a third-party telephony benchmark (Jambonz) measuring **audio-only** replies, not continuous 720p desktop video + function calling. Actual desktop video + tool-call latency on DashScope remains unverified from this host.

### 4.5 Discovered Free-Tier Gemini Model Inventory

Querying `/v1beta/models` on the key returned **71 total models**:
- **`bidiGenerateContent` (Live WebSocket):** `gemini-4-live`, `gemini-3.8-live`, `gemini-3.8-live-extended-thinking`, `gemini-3.1-flash-live-preview`, `gemini-2.5-flash-native-audio-latest`, `gemini-2.5-flash-native-audio-preview-09-2025`, `gemini-2.5-flash-native-audio-preview-12-2025`, `gemini-robotics-er-2-streaming-preview`, `gemini-4-live-translate`, `gemini-3.5-live-translate-preview`, `gemini-3.5-transcribe-live`, `gemini-transcribe-live-1`.
- **Relevant Flash / Lite / Computer-Use (`generateContent`):** `gemini-3.5-flash-lite`, `gemini-3.1-flash-lite`, `gemini-3.1-flash-lite-preview`, `gemini-2.5-flash-lite`, `gemini-3.8-flash`, `gemini-3.7-flash`, `gemini-3.6-flash`, `gemini-3.5-flash`, `gemini-3-flash-preview`, `gemini-omni-1.2-flash`, `gemini-omni-1.1-flash`, `gemini-omni-flash-preview`, `gemini-2.5-computer-use-preview-10-2025`.

---

## 5. Protocol & Implementation Gotchas Caught

1. **WebSocket service path:** Must include `.GenerativeService.BidiGenerateContent` (`/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent`). Omitting `.GenerativeService` returns `HTTP/1.1 404 Not Found`.
2. **`responseModalities` on Live models:** `gemini-4-live` and `gemini-3.8-live` reject `["TEXT"]` with close code `1007`. Using `["AUDIO"]` alongside declared `functionDeclarations` still returns `toolCall` JSON silently (`audioB64=0`) on action turns.
3. **Video frame field & settle timing:** Must send frames via `realtimeInput.video` (legacy `mediaChunks` was ignored in context). Firing `realtimeInput.video` and `clientContent` (`turnComplete: true`) back-to-back with 0 ms gap causes Turn 1 to evaluate before the image enters context; continuous DXGI frame streaming or a brief settle window avoids this.
4. **`gemini-3.5-flash-lite` thinking flag:** Rejects `thinkingBudget: 0` (HTTP 400); requires `thinkingLevel: "minimal"`.
5. **OpenRouter `qwen/qwen3.8-omni-flash` floor:** Setting `reasoning: { enabled: false }` drops reasoning tokens from 40 to 0, but TTFT stays around ~2.5 s due to proxy and non-realtime turn prefill overhead.

---

## 6. Pricing & Per-Minute Cost Audit

Unit token rates matter less than **rate × tokens per frame × context compounding**:

- Measured 1280x720 PNG density: **`264` IMAGE tokens** on `gemini-4-live` / `gemini-3.8-live`, **`945–975` prompt tokens** on OpenRouter `qwen/qwen3.8-omni-flash`, **`1,132` prompt tokens** on `gemini-3.5-flash-lite` HTTP SSE.

### Group A: True Full-Duplex Live Video + Audio WebSocket Models

Baseline assumptions before context compounding: **1 FPS at 1280x720** + **30 s/min active speech** + **30 short tool calls/min (~900 text output tokens)**, silent action-only mode:

| Model | Video/Img In | Audio In | Text Out (Audio Out) | Tok / 720p Frame | Raw Cost / Min | Raw Cost / Hr | Limits / Notes |
|---|---|---|---|---|---|---|---|
| **`qwen3.8-omni-flash-realtime`** (Alibaba SG official USD card) | \$0.23 / 1M | \$0.93 / 1M | \$0.70 / 1M (\$1.87; dual-billed w/ text if speaking) | ~945 *(~360 at 450p)* | **~\$0.014 / min** *(~\$0.006 at 450p)* | **~\$0.86 / hr** *(~\$0.38 at 450p)* | No SG free tier; hard cap 240 s video / 196,608 input tokens per session; India blocked on signup |
| **`gemini-4-live` / `gemini-3.8-live`** (Google) | \$1.00 / 1M | \$3.00 / 1M | \$4.50 / 1M (\$12.00) | **264** (measured) | **~\$0.023 / min** | **~\$1.39 / hr** | Free tier available on AI Studio; 19.7 ms TCP from this host |
| **`gpt-realtime-2.1-mini`** (OpenAI) | \$0.80 / 1M | \$10.00 / 1M (\$0.30 cached) | \$2.40 / 1M (\$20.00) | ~765 (high detail) | **~\$0.046 / min** | **~\$2.78 / hr** | Frame-based video; highest audio rate in group |

### Group B: Local STT in Rust + Turn-Based Vision (15 Changed Frames/Min)

| Model (Turn-Based, Native API) | Image/Video In | Output | Tok / 720p Frame | Raw Cost / Min | Raw Cost / Hr | Notes |
|---|---|---|---|---|---|---|
| **`gemini-3.5-flash-lite`** | \$0.25–\$0.30 / 1M | \$1.50 / 1M | 1,132 (measured) | **~\$0.0025 / min** | **~\$0.15 / hr** | ~990 ms warm TTFT; GA Computer Use ecosystem |
| **`qwen3.8-omni-flash`** (Standard) | \$0.15 / 1M (\$0.016 cached) | \$0.47 / 1M | 945–975 (measured) | **~\$0.0026 / min** | **~\$0.15 / hr** | ~2.5 s TTFT on OpenRouter; 0.2 px accuracy |
| **`GLM-5.3-Flash`** (Z.ai) | \$0.03–\$0.15 / 1M | \$0.11–\$0.50 / 1M | Varies | **<\$0.001 / min** | **<\$0.06 / hr** | Cheapest raw token tier, no native live video socket |
| **`GPT-6.1 Terra`** (OpenAI API) | \$1.00 / 1M (\$0.05 cached) | \$5.00 / 1M | ~765 | **~\$0.016 / min** | **~\$0.96 / hr** | Strongest GUI accuracy, turn-based only on public API |

### Context-Accumulation Multiplier & Mitigations

On unpruned live sessions, historical turns re-accumulate across the session window, multiplying effective per-minute costs by **5x–10x** over multi-minute runs (e.g., turning \$0.014–\$0.023/min into \$0.08–\$0.20/min). The Rust harness counters this with:
1. **DXGI dirty-rect gating** (skip idle frames; cuts frame volume ~60–80%).
2. **Silero VAD gating** (stream audio only during speech).
3. **Rolling 60–90 s session resets** with a short text state recap to keep context flat.

---

## 7. Transport Verdict for Phase 1

1. **Primary Live Transport:** **`gemini-4-live`** over native `BidiGenerateContent` WebSocket — **613–619 ms** to `click` tool call (**~4x faster** than OpenRouter Qwen), **264 tokens/frame** (**3.6x leaner** than OpenRouter Qwen), **1.2–1.3 px** grounding error, works immediately on the free-tier key in `creds/gemini-api-key.txt`, and supports combined audio + video.
2. **Secondary Turn-Based / Refinement Backends:** **`gemini-3.5-flash-lite`** (`990 ms` warm, `0.2 px` error) and OpenRouter **`qwen/qwen3.8-omni-flash`** (`$0.00017/frame`, `0.2 px` error) behind the same `ModelTransport` trait.
3. **Deferred:** Native Alibaba DashScope (`qwen3.8-omni-flash-realtime`) stays behind a trait interface until Alibaba Cloud supports India signups or an international key is available.

---

## 8. End-to-End Spoken-Audio & Chained UI Prototype Addendum

While Section 4.3 tested synthetic colored rectangles with text `clientContent` (`0.3 s` dummy PCM), the live Python Win32 prototypes in [prototype/PROTOTYPE_RESULTS.md](prototype/PROTOTYPE_RESULTS.md) validated `models/gemini-4-live` with **zero text prompt** (real spoken `16 kHz` WAV audio only) against realistic `105x30 px` labeled desktop controls on `1920x1080`:

- **Client VAD vs. Server VAD (`"Click the Export CSV button."`):** Client-driven `activityStart`/`activityEnd` hit `Export CSV` in **`786.7 ms`** post-speech (`3.18 px` raw, `0.00 px` snapped, `6.95 ms` `SendInput` confirm) vs. **`973.0 ms`** on server automatic VAD (`+186.3 ms` silence penalty).
- **3-Step Dynamic Chain (`Run Diagnostics` -> `Export CSV` -> `Save Changes`):** Confirmed `contextWindowCompression.slidingWindow = True`, multimodal `functionResponses[].parts = True`, `0.00 px` snapped clicks across all 3 dynamic controls in **`2,989.9 ms`** total post-speech-to-Step-3-click (`778.4 ms`, `1,128.3 ms`, `620.0 ms` per step), and observed `180,480 B` post-tool audio emission in an earlier run confirming the need for client-side Silent Act Mode suppression.
