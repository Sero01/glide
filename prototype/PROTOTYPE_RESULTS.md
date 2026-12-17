# Audio-to-Click End-to-End Prototype Results

Measured on local Windows host (`1920x1080` Per-Monitor DPI v2) against `models/gemini-4-live` (`BidiGenerateContent` WebSocket) with **zero text prompt in `clientContent`** (spoken audio + live desktop screenshot only).

## 1. Local Pipeline & Asset Verification

- **Display / DPI:** `1920x1080` primary monitor (`SetProcessDpiAwarenessContext(-4)` = Per-Monitor DPI v2)
- **Target Control (`Export CSV`):** box `(974, 398)` -> `(1079, 428)`, size `105x30 px`, center `(1026, 413)`
- **All 9 UI Controls (`105x30 px`):** `New Project` (602,398), `Import JSON` (726,398), `Run Diagnostics` (850,398), `Export CSV` (974,398), `Sync Cloud` (1098,398), `Preferences` (602,754), `Clear Cache` (726,754), `Save Changes` (1105,754), `Cancel` (1229,754)
- **Spoken WAV (`prototype/instruction.wav`):** `16000 Hz` mono PCM16, `2040.0 ms` (`51` x `40 ms` chunks), last non-zero sample at `2004.94 ms`, `rms = 3563.1`, `peak = 19275`
- **Screen Capture (`BitBlt` + `GetDIBits`):** `62.32 ms`
- **Resize (`1920x1080 -> 1280x720` NumPy) + PNG Encode:** `71.90 ms` (`resize 61.46 ms` + `zlib level=1 10.44 ms`, `125,503` bytes, saved to `prototype/captured_desktop.png`)

## 2. Trial Comparison (Client VAD vs. Server Automatic VAD)

| Metric | Trial A (Client-Driven VAD) | Trial B (Server Automatic VAD) |
|---|---|---|
| **WS Connect / Setup** | 242.8 ms / 409.4 ms | 138.5 ms / 384.8 ms |
| **Spoken Stream Duration** | 2051.1 ms | 2051.6 ms |
| **Trailing Silence Pumped** | 0 ms (`activityEnd`) | 1000 ms (25 chunks) |
| **Post-Speech -> `toolCall`** | **786.7 ms** | **973.0 ms** |
| **Predicted Args** | `(536, 383)` `Export CSV` | `(536, 383)` `Export CSV` |
| **Raw Pixel & Error** | `(1029, 414)` / **3.18 px** (InBox: True) | `(1029, 414)` / **3.18 px** (InBox: True) |
| **Snapped Pixel & Error** | `(1026, 413)` / **0.00 px** (InBox: True) | `(1026, 413)` / **0.00 px** (InBox: True) |
| **Win32 `SendInput` + GUI Confirm** | Export CSV at (1026, 413) in **6.95 ms** | Export CSV at (1026, 413) in **1.33 ms** |
| **Post-`toolResponse` -> `turnComplete`** | 0.9 ms | 0.6 ms |
| **Audio Emitted (Pre / Post Tool)** | 0 B / 0 B | 0 B / 0 B |
| **Usage (Pre-Tool)** | — | — |
| **Usage (Post-Tool)** | prompt=650 (IMG:264, AUD:49, TXT:241), thoughts=32, resp=25 | prompt=664 (IMG:264, AUD:55, TXT:246), thoughts=32, resp=25 |

## 3. Observations

- **Server VAD Silence Penalty:** Trial B waited `+186.3 ms` relative to Trial A after the last spoken sample (`1000 ms` of trailing silence sent before `toolCall`).
- **End-to-End Local Perception + Actuation Overhead:** `141.17 ms` total (`capture 62.32 ms` + `resize/PNG 71.90 ms` + `SendInput/GUI 6.95 ms`).

## 4. 3-Step Closed-Loop Chained Voice Prototype (`Run Diagnostics` -> `Export CSV` -> `Save Changes`)

- **Spoken Instruction (`prototype/chained_instruction.wav`):** `"First click Run Diagnostics, then click Export CSV, and finally click Save Changes."` (`16000 Hz` mono PCM16, `6120.0 ms`, `153` x `40 ms` chunks, `rms = 3310.4`)
- **`contextWindowCompression.slidingWindow` Supported:** `True`
- **Multimodal `functionResponses[].parts` Supported:** `True`
- **WS Connect / Setup:** `163.5 ms` / `356.0 ms`
- **Frame 0 Capture + Resize/PNG:** `44.69 ms` capture + `84.06 ms` resize/PNG (`127,835` bytes)
- **Total Post-Speech -> Step 3 GUI Click Confirmed:** `2989.9 ms`
- **Post-Step-3 `toolResponse` -> `turnComplete`:** `968.5 ms`
- **Audio Emitted (During Chain / Post-Task):** `0 B` / `0 B`

| Step | Expected Control | Trigger Latency | Predicted Args | Raw Pixel & Error | Snapped Pixel & Error (Mode) | GUI Click Confirm | Post-Click Frame Cap+Enc | IMAGE Tokens |
|---|---|---|---|---|---|---|---|---|
| 1 | `Run Diagnostics` | **778.4 ms** (post-speech) | `(471, 382)` `Run Diagnostics` | `(904, 413)` / **2.36 px** (InBox: True) | `(902, 413)` / **0.00 px** (`local_magnetic`) | Run Diagnostics (902,413) in **19.50 ms** | 27.1 ms + 86.7 ms | 264 |
| 2 | `Export CSV` | **1128.3 ms** (post-toolResponse) | `(419, 633)` `Export CSV` | `(804, 684)` / **349.74 px** (InBox: False) | `(1026, 413)` / **0.00 px** (`global_uia_label`) | Export CSV (1026,413) in **18.07 ms** | 46.1 ms + 84.2 ms | — |
| 3 | `Save Changes` | **620.0 ms** (post-toolResponse) | `(598, 712)` `Save Changes` | `(1148, 769)` / **8.84 px** (InBox: True) | `(1157, 769)` / **0.00 px** (`local_magnetic`) | Save Changes (1157,769) in **18.55 ms** | 47.0 ms + 87.7 ms | 396 |

- **Final Session Usage Snapshot:** `prompt=1295` (IMG:462, AUD:151, TXT:443), `thoughts=33`, `response=33` ({})
- **Diagnostic Finding (Prior Run Without Multimodal `toolResponse`):** Pushing post-click screenshots only via `realtimeInput.video` while suspended on a blocking `toolCall` kept `IMAGE=264` flat on Steps 2 and 3 (leaving `Save Changes` unseen on Step 3 and extrapolating `+66` to `Sync Cloud`), and an unguarded magnetic snap accepted `Sync Cloud` at `0.27` label similarity. In that prior run, the model also emitted `180,480 B` (~3.76 s) of post-`toolResponse` spoken audio despite the silent system instruction. Delivering the updated frame atomically inside `toolResponse`, enforcing `MIN_SNAP_SIMILARITY = 0.55` (with global UIA label fallback `>= 0.85`), and dropping outbound audio PCM in Silent Act Mode resolves all three issues.
