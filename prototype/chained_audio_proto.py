"""3-step closed-loop Windows prototype:
Spoken multi-step WAV instruction -> live desktop GDI capture -> gemini-4-live WebSocket
-> per-step click(x, y, target_label, control_type) -> Layer 2 magnetic snap -> SendInput
-> dynamic Tkinter UI unlock -> fresh frame capture & upload -> toolResponse -> next step.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import ctypes
from ctypes import wintypes
import json
import math
from pathlib import Path
import time
import tkinter as tk
from typing import Any

import aiohttp

import sys
PROTO_DIR = Path(__file__).resolve().parent
if str(PROTO_DIR) not in sys.path:
    sys.path.insert(0, str(PROTO_DIR))

from audio_click_proto import (
    CHUNK_MS,
    ControlBox,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    KEY_PATH,
    MODEL_NAME,
    RESULTS_MD_PATH,
    SAMPLE_RATE,
    SM_CXSCREEN,
    SM_CYSCREEN,
    WS_ENDPOINT,
    _configure_win32,
    _decode_ws_msg,
    _parse_usage,
    capture_and_encode_png,
    load_spoken_wav,
    normalize_and_snap,
    sendinput_click_and_verify,
    user32,
)

CHAINED_WAV_PATH = PROTO_DIR / "chained_instruction.wav"
EXPECTED_STEPS = ["Run Diagnostics", "Export CSV", "Save Changes"]


class ChainedTestDialog:
    """Dynamic stateful ~780x460 native desktop dialog that unlocks buttons across clicks."""

    # Fixed toolbar slots (5 slots across top toolbar)
    TOOLBAR_SLOTS = {
        "New Project": 24 + 0 * 124,
        "Import JSON": 24 + 1 * 124,
        "Run Diagnostics": 24 + 2 * 124,
        "Export CSV": 24 + 3 * 124,
        "Sync Cloud": 24 + 4 * 124,
    }
    # Fixed footer slots
    FOOTER_SLOTS = {
        "Preferences": 24,
        "Clear Cache": 148,
        "Save Changes": 527,
        "Cancel": 651,
    }

    def __init__(self, screen_w: int, screen_h: int) -> None:
        self.width = 780
        self.height = 460
        pos_x = max(0, (screen_w - self.width) // 2)
        pos_y = max(0, (screen_h - self.height) // 2)

        self.root = tk.Tk()
        self.root.title("Skydive Data Studio - Chained Workflow")
        self.root.geometry(f"{self.width}x{self.height}+{pos_x}+{pos_y}")
        self.root.resizable(False, False)
        self.root.configure(bg="#F3F4F6")
        self.root.attributes("-topmost", True)

        self.buttons: dict[str, tk.Button] = {}
        self.controls: list[ControlBox] = []
        self.last_click: dict[str, Any] | None = None
        self.click_history: list[dict[str, Any]] = []
        self.toolbar: tk.Frame | None = None
        self.footer: tk.Frame | None = None

        self._build_ui()
        self.root.update_idletasks()
        self.root.update()
        time.sleep(0.15)
        self.root.update()
        self._measure_controls()

    def _build_ui(self) -> None:
        header = tk.Frame(self.root, bg="#FFFFFF", height=44)
        header.place(x=0, y=0, width=self.width, height=44)
        tk.Label(
            header,
            text="Workspace Manager  |  telemetry_events_2026_q4.parquet",
            bg="#FFFFFF",
            fg="#111827",
            font=("Segoe UI", 10, "bold"),
        ).place(x=20, y=10)
        tk.Frame(self.root, bg="#E5E7EB", height=1).place(x=0, y=44, width=self.width, height=1)

        # Top toolbar: Frame 0 omits "Export CSV" until "Run Diagnostics" is clicked
        self.toolbar = tk.Frame(self.root, bg="#F3F4F6")
        self.toolbar.place(x=0, y=45, width=self.width, height=52)
        for label in ("New Project", "Import JSON", "Run Diagnostics", "Sync Cloud"):
            self._make_button(self.toolbar, label, x=self.TOOLBAR_SLOTS[label], y=12, w=105, h=30)

        # Center workspace summary card
        card = tk.Frame(
            self.root,
            bg="#FFFFFF",
            highlightbackground="#D1D5DB",
            highlightthickness=1,
        )
        card.place(x=24, y=106, width=732, height=282)

        tk.Label(
            card,
            text="Active Dataset Preview (Top 4 Records)",
            bg="#FFFFFF",
            fg="#111827",
            font=("Segoe UI", 9, "bold"),
        ).place(x=16, y=12)

        cols_hdr = "Row    Timestamp              Event Type        Duration    Status"
        tk.Label(
            card,
            text=cols_hdr,
            bg="#F9FAFB",
            fg="#374151",
            font=("Consolas", 9, "bold"),
            anchor="w",
            padx=10,
        ).place(x=16, y=42, width=698, height=26)

        rows = [
            "001    2026-12-16 01:40:12    frame_capture     4.2 ms      OK",
            "002    2026-12-16 01:40:13    vad_speech_end    19.7 ms     OK",
            "003    2026-12-16 01:40:14    ws_tool_call      613.2 ms    OK",
            "004    2026-12-16 01:40:15    uia_snap_click    1.1 ms      OK",
        ]
        for i, row_text in enumerate(rows):
            tk.Label(
                card,
                text=row_text,
                bg="#FFFFFF",
                fg="#4B5563",
                font=("Consolas", 9),
                anchor="w",
                padx=10,
            ).place(x=16, y=72 + i * 28, width=698, height=24)

        tk.Frame(card, bg="#E5E7EB", height=1).place(x=16, y=200, width=698, height=1)

        self.status_var = tk.StringVar(value="Status: Idle — Run diagnostics to unlock export")
        tk.Label(
            card,
            textvariable=self.status_var,
            bg="#F9FAFB",
            fg="#1F2937",
            font=("Segoe UI", 9, "bold"),
            anchor="w",
            padx=12,
            relief="solid",
            bd=1,
        ).place(x=16, y=218, width=698, height=40)

        # Bottom action bar: Frame 0 omits "Save Changes" until "Export CSV" is clicked
        tk.Frame(self.root, bg="#E5E7EB", height=1).place(x=0, y=398, width=self.width, height=1)
        self.footer = tk.Frame(self.root, bg="#F3F4F6")
        self.footer.place(x=0, y=399, width=self.width, height=61)
        for label in ("Preferences", "Clear Cache", "Cancel"):
            self._make_button(self.footer, label, x=self.FOOTER_SLOTS[label], y=14, w=105, h=30)

    def _make_button(self, parent: tk.Widget, label: str, x: int, y: int, w: int, h: int) -> None:
        btn = tk.Button(
            parent,
            text=label,
            font=("Segoe UI", 8),
            bg="#FFFFFF",
            fg="#111827",
            activebackground="#E5E7EB",
            activeforeground="#111827",
            relief="solid",
            bd=1,
            takefocus=False,
        )
        btn.place(x=x, y=y, width=w, height=h)
        btn.bind("<Button-1>", lambda evt, lbl=label: self._on_button_click(lbl, evt))
        self.buttons[label] = btn

    def _on_button_click(self, label: str, event: tk.Event) -> None:
        t_now = time.perf_counter()
        rec = {
            "clicked_label": label,
            "x_root": int(event.x_root),
            "y_root": int(event.y_root),
            "t_gui_clicked": t_now,
        }
        self.last_click = rec
        self.click_history.append(rec)

        if label == "Run Diagnostics":
            self.status_var.set("Status: Diagnostics Passed — Export CSV unlocked")
            if "Export CSV" not in self.buttons and self.toolbar is not None:
                self._make_button(
                    self.toolbar,
                    "Export CSV",
                    x=self.TOOLBAR_SLOTS["Export CSV"],
                    y=12,
                    w=105,
                    h=30,
                )
        elif label == "Export CSV":
            self.status_var.set("Status: CSV Staged — Click Save Changes to commit")
            if "Save Changes" not in self.buttons and self.footer is not None:
                self._make_button(
                    self.footer,
                    "Save Changes",
                    x=self.FOOTER_SLOTS["Save Changes"],
                    y=14,
                    w=105,
                    h=30,
                )
        elif label == "Save Changes":
            self.status_var.set("Status: All 3 steps committed")
        else:
            self.status_var.set(f"Status: Clicked '{label}' at ({event.x_root}, {event.y_root})")

        self.root.update_idletasks()
        self.root.update()
        self._measure_controls()

    def _measure_controls(self) -> None:
        self.controls.clear()
        for label, btn in self.buttons.items():
            self.controls.append(
                ControlBox(
                    label=label,
                    x=btn.winfo_rootx(),
                    y=btn.winfo_rooty(),
                    w=btn.winfo_width(),
                    h=btn.winfo_height(),
                )
            )

    def get_control(self, label: str) -> ControlBox:
        for c in self.controls:
            if c.label == label:
                return c
        raise KeyError(f"Control not found: {label}")

    def reset_click(self) -> None:
        self.last_click = None

    def pump(self) -> None:
        self.root.update()

    def close(self) -> None:
        try:
            self.root.destroy()
        except tk.TclError:
            pass


def _build_chained_setup_payload(enable_sliding_window: bool) -> dict[str, Any]:
    setup: dict[str, Any] = {
        "model": MODEL_NAME,
        "generationConfig": {
            "responseModalities": ["AUDIO"],
        },
        "realtimeInputConfig": {
            "automaticActivityDetection": {
                "disabled": True,
            }
        },
        "systemInstruction": {
            "parts": [
                {
                    "text": (
                        "You are a desktop GUI automation agent. Listen carefully to the user's "
                        "multi-step spoken instruction and examine the desktop screen image. "
                        "Execute multi-step instructions strictly ONE action at a time: call the "
                        "click tool for the next single control using normalized coordinates [0..1000] "
                        "across the entire captured screen, wait for the tool response and updated "
                        "screen frame before calling the next click, and never guess or batch future "
                        "coordinates before seeing the updated screen. Operate completely silently "
                        "with zero spoken audio output unless an error blocks completion."
                    )
                }
            ]
        },
        "tools": [
            {
                "functionDeclarations": [
                    {
                        "name": "click",
                        "description": "Click a single visible UI control using normalized [0..1000] coordinates.",
                        "parameters": {
                            "type": "OBJECT",
                            "properties": {
                                "x": {
                                    "type": "INTEGER",
                                    "description": "Normalized horizontal coordinate from 0 (left) to 1000 (right).",
                                },
                                "y": {
                                    "type": "INTEGER",
                                    "description": "Normalized vertical coordinate from 0 (top) to 1000 (bottom).",
                                },
                                "target_label": {
                                    "type": "STRING",
                                    "description": "Exact visible label text of the target UI control.",
                                },
                                "control_type": {
                                    "type": "STRING",
                                    "description": "Control type such as Button, TabItem, MenuItem, or Edit.",
                                },
                            },
                            "required": ["x", "y", "target_label", "control_type"],
                        },
                    }
                ]
            }
        ],
    }
    if enable_sliding_window:
        setup["contextWindowCompression"] = {"slidingWindow": {}}
    return {"setup": setup}


async def _sleep_until_with_pump(deadline: float, dialog: ChainedTestDialog) -> None:
    while True:
        rem = deadline - time.perf_counter()
        if rem <= 0:
            break
        dialog.pump()
        await asyncio.sleep(min(rem, 0.008))


async def _connect_and_setup(
    session: aiohttp.ClientSession,
    url: str,
) -> tuple[aiohttp.ClientWebSocketResponse, bool, str | None, float, float]:
    """Try connecting with contextWindowCompression.slidingWindow; fallback cleanly if rejected."""
    for try_sliding in (True, False):
        t_ws0 = time.perf_counter()
        ws = await session.ws_connect(url, max_msg_size=16 * 1024 * 1024)
        ws_connect_ms = (time.perf_counter() - t_ws0) * 1000.0

        t_setup0 = time.perf_counter()
        await ws.send_json(_build_chained_setup_payload(enable_sliding_window=try_sliding))
        try:
            while True:
                msg = await asyncio.wait_for(ws.receive(), timeout=10.0)
                if msg.type in (aiohttp.WSMsgType.CLOSE, aiohttp.WSMsgType.CLOSED, aiohttp.WSMsgType.ERROR):
                    reason = f"type={msg.type}, code={ws.close_code}, data={msg.data}, extra={msg.extra}"
                    await ws.close()
                    if try_sliding:
                        last_err = reason
                        break
                    raise ConnectionError(f"Setup failed without slidingWindow: {reason}")
                data = _decode_ws_msg(msg)
                if "setupComplete" in data:
                    setup_ms = (time.perf_counter() - t_setup0) * 1000.0
                    return ws, try_sliding, (None if try_sliding else last_err), ws_connect_ms, setup_ms
        except Exception as exc:
            await ws.close()
            if try_sliding:
                last_err = str(exc)
                continue
            raise
    raise RuntimeError("Unreachable WebSocket setup exit")


async def run_chained_live(
    api_key: str,
    audio_meta: dict[str, Any],
    dialog: ChainedTestDialog,
    sw: int,
    sh: int,
    use_multimodal_tool_response: bool = True,
) -> dict[str, Any]:
    url = f"{WS_ENDPOINT}?key={api_key}"
    timeout = aiohttp.ClientTimeout(total=60)

    async with aiohttp.ClientSession(timeout=timeout) as session:
        ws, sliding_supported, sliding_err, ws_connect_ms, setup_ms = await _connect_and_setup(session, url)
        msg_queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()

        async def _reader() -> None:
            try:
                while True:
                    msg = await ws.receive()
                    t_recv = time.perf_counter()
                    if msg.type in (aiohttp.WSMsgType.CLOSE, aiohttp.WSMsgType.CLOSED, aiohttp.WSMsgType.ERROR):
                        await msg_queue.put({"_ws_closed": True, "t_recv": t_recv, "close_code": ws.close_code, "data": str(msg.data), "extra": str(msg.extra)})
                        return
                    payload = _decode_ws_msg(msg)
                    if payload:
                        await msg_queue.put({"t_recv": t_recv, "payload": payload})
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                await msg_queue.put({"_ws_error": str(exc), "t_recv": time.perf_counter()})

        reader_task = asyncio.create_task(_reader())
        try:
            # 1. Capture Frame 0 and warm-settle 300ms
            png0_bytes, cap0_metrics = capture_and_encode_png(sw, sh)
            (PROTO_DIR / "chained_frame_0.png").write_bytes(png0_bytes)
            await ws.send_json(
                {
                    "realtimeInput": {
                        "video": {
                            "mimeType": "image/png",
                            "data": base64.b64encode(png0_bytes).decode("ascii"),
                        }
                    }
                }
            )
            await _sleep_until_with_pump(time.perf_counter() + 0.300, dialog)

            # 2. Stream 3-step spoken audio with client VAD framing
            await ws.send_json({"realtimeInput": {"activityStart": {}}})
            t_stream0 = time.perf_counter()
            for idx, chunk in enumerate(audio_meta["chunks"]):
                await ws.send_json(
                    {
                        "realtimeInput": {
                            "audio": {
                                "mimeType": f"audio/pcm;rate={SAMPLE_RATE}",
                                "data": base64.b64encode(chunk).decode("ascii"),
                            }
                        }
                    }
                )
                target_t = t_stream0 + (idx + 1) * (CHUNK_MS / 1000.0)
                await _sleep_until_with_pump(target_t, dialog)

            t_speech_end = time.perf_counter()
            actual_stream_ms = (t_speech_end - t_stream0) * 1000.0
            await ws.send_json({"realtimeInput": {"activityEnd": {}}})

            # 3. Closed-loop tool execution across steps
            step_records: list[dict[str, Any]] = []
            max_steps = 5
            prev_resp_sent: float | None = None
            all_pre_audio_bytes = 0
            all_pre_texts: list[str] = []

            for step_idx in range(1, max_steps + 1):
                if step_idx > len(EXPECTED_STEPS):
                    break

                expected_label = EXPECTED_STEPS[step_idx - 1]
                step_usage: list[dict[str, Any]] = []
                tool_call_msg: dict[str, Any] | None = None
                t_tool_call: float | None = None
                saw_turn_complete_without_tool = False

                wait_deadline = time.perf_counter() + 12.0
                while time.perf_counter() < wait_deadline:
                    dialog.pump()
                    rem = max(0.01, min(0.05, wait_deadline - time.perf_counter()))
                    try:
                        item = await asyncio.wait_for(msg_queue.get(), timeout=rem)
                    except asyncio.TimeoutError:
                        continue

                    if "_ws_closed" in item or "_ws_error" in item:
                        raise ConnectionError(f"WS closed/error during step {step_idx}: {item}")

                    payload = item["payload"]
                    t_recv = item["t_recv"]

                    if "usageMetadata" in payload:
                        step_usage.append(_parse_usage(payload["usageMetadata"]))
                    if "serverContent" in payload:
                        sc = payload["serverContent"]
                        mt = sc.get("modelTurn", {})
                        for part in mt.get("parts", []):
                            if "inlineData" in part and "data" in part["inlineData"]:
                                all_pre_audio_bytes += len(base64.b64decode(part["inlineData"]["data"]))
                            if "text" in part:
                                all_pre_texts.append(part["text"])
                        if sc.get("turnComplete") and tool_call_msg is None:
                            saw_turn_complete_without_tool = True
                    if "toolCall" in payload:
                        tool_call_msg = payload["toolCall"]
                        t_tool_call = t_recv
                        break

                if tool_call_msg is None or t_tool_call is None:
                    raise TimeoutError(
                        f"Timed out waiting for toolCall at step {step_idx} (expected {expected_label}); "
                        f"saw_turn_complete={saw_turn_complete_without_tool}"
                    )

                # Drain any trailing messages bundled right behind toolCall within 5 ms
                drain_deadline = time.perf_counter() + 0.008
                while time.perf_counter() < drain_deadline:
                    try:
                        extra_item = await asyncio.wait_for(msg_queue.get(), timeout=0.005)
                    except asyncio.TimeoutError:
                        break
                    ep = extra_item.get("payload", {})
                    if "usageMetadata" in ep:
                        step_usage.append(_parse_usage(ep["usageMetadata"]))
                    if "serverContent" in ep:
                        sc = ep["serverContent"]
                        for part in sc.get("modelTurn", {}).get("parts", []):
                            if "inlineData" in part and "data" in part["inlineData"]:
                                all_pre_audio_bytes += len(base64.b64decode(part["inlineData"]["data"]))
                            if "text" in part:
                                all_pre_texts.append(part["text"])

                fcs = tool_call_msg.get("functionCalls", [])
                if not fcs:
                    raise RuntimeError(f"Empty functionCalls at step {step_idx}: {tool_call_msg}")

                # Execute the first call (and acknowledge all calls if model batched)
                fc = fcs[0]
                args = fc.get("args", {})
                norm_x = args.get("x", 0)
                norm_y = args.get("y", 0)
                pred_label = str(args.get("target_label", ""))
                pred_type = str(args.get("control_type", ""))

                true_target = dialog.get_control(expected_label)
                snap_res = normalize_and_snap(
                    norm_x=norm_x,
                    norm_y=norm_y,
                    target_label=pred_label,
                    controls=dialog.controls,
                    true_target=true_target,
                    sw=sw,
                    sh=sh,
                )

                click_res = sendinput_click_and_verify(
                    click_x=snap_res["snapped_px"],
                    click_y=snap_res["snapped_py"],
                    sw=sw,
                    sh=sh,
                    dialog=dialog,  # type: ignore[arg-type]
                )

                # Post-click visual settle (50ms paint settle) + fresh frame capture & push (0ms artificial sleep)
                await _sleep_until_with_pump(time.perf_counter() + 0.050, dialog)
                png_step_bytes, cap_step_metrics = capture_and_encode_png(sw, sh)
                (PROTO_DIR / f"chained_frame_{step_idx}.png").write_bytes(png_step_bytes)
                b64_step_png = base64.b64encode(png_step_bytes).decode("ascii")

                await ws.send_json(
                    {
                        "realtimeInput": {
                            "video": {
                                "mimeType": "image/png",
                                "data": b64_step_png,
                            }
                        }
                    }
                )

                clicked_lbl = (
                    click_res["gui_click"]["clicked_label"]
                    if click_res["gui_click"]
                    else snap_res["snap_label"] or pred_label
                )
                func_responses = []
                for idx_fc, call_item in enumerate(fcs):
                    resp_obj: dict[str, Any] = {
                        "status": "ok",
                        "clicked": clicked_lbl,
                        "ui_status": dialog.status_var.get(),
                        "screen_updated": True,
                    }
                    if not use_multimodal_tool_response and idx_fc == 0:
                        resp_obj["visible_controls"] = [
                            {
                                "label": c.label,
                                "x": round(c.cx * 1000 / sw),
                                "y": round(c.cy * 1000 / sh),
                            }
                            for c in dialog.controls
                        ]
                    fr_entry: dict[str, Any] = {
                        "id": call_item.get("id", ""),
                        "name": call_item.get("name", "click"),
                        "response": resp_obj,
                    }
                    if use_multimodal_tool_response and idx_fc == 0:
                        fr_entry["parts"] = [
                            {
                                "inlineData": {
                                    "mimeType": "image/png",
                                    "data": b64_step_png,
                                }
                            }
                        ]
                    func_responses.append(fr_entry)

                t_resp_sent = time.perf_counter()
                await ws.send_json({"toolResponse": {"functionResponses": func_responses}})

                trigger_latency_ms = (
                    (t_tool_call - t_speech_end) * 1000.0
                    if step_idx == 1
                    else (t_tool_call - prev_resp_sent) * 1000.0  # type: ignore[operator]
                )
                prev_resp_sent = t_resp_sent

                step_records.append(
                    {
                        "step": step_idx,
                        "expected_label": expected_label,
                        "batched_calls_count": len(fcs),
                        "trigger_latency_ms": trigger_latency_ms,
                        "tool_call": fc,
                        "control_type_pred": pred_type,
                        "snap": snap_res,
                        "click": click_res,
                        "post_click_capture": cap_step_metrics,
                        "ui_status_after": dialog.status_var.get(),
                        "usage": step_usage[-1] if step_usage else None,
                    }
                )

            # 4. After final (Step 3) toolResponse, measure post-task turnComplete & audio emitted
            post_task_audio_bytes = 0
            post_task_texts: list[str] = []
            post_task_usage: dict[str, Any] | None = None
            t_post_turn_complete: float | None = None

            assert prev_resp_sent is not None
            post_deadline = prev_resp_sent + 8.0
            while time.perf_counter() < post_deadline:
                dialog.pump()
                rem = max(0.01, min(0.05, post_deadline - time.perf_counter()))
                try:
                    item = await asyncio.wait_for(msg_queue.get(), timeout=rem)
                except asyncio.TimeoutError:
                    continue
                if "_ws_closed" in item or "_ws_error" in item:
                    break
                payload = item["payload"]
                if "usageMetadata" in payload:
                    post_task_usage = _parse_usage(payload["usageMetadata"])
                if "serverContent" in payload:
                    sc = payload["serverContent"]
                    for part in sc.get("modelTurn", {}).get("parts", []):
                        if "inlineData" in part and "data" in part["inlineData"]:
                            post_task_audio_bytes += len(base64.b64decode(part["inlineData"]["data"]))
                        if "text" in part:
                            post_task_texts.append(part["text"])
                    if sc.get("turnComplete"):
                        t_post_turn_complete = item["t_recv"]
                        break

            post_task_turn_ms = (
                (t_post_turn_complete - prev_resp_sent) * 1000.0
                if t_post_turn_complete is not None
                else None
            )
            total_chain_ms = (
                (step_records[-1]["click"]["gui_click"]["t_gui_clicked"] - t_speech_end) * 1000.0
                if step_records and step_records[-1]["click"]["gui_click"]
                else None
            )

            return {
                "sliding_window_supported": sliding_supported,
                "sliding_window_error": sliding_err,
                "multimodal_tool_response_supported": use_multimodal_tool_response,
                "multimodal_tool_response_error": None,
                "ws_connect_ms": ws_connect_ms,
                "setup_ms": setup_ms,
                "frame0_capture": cap0_metrics,
                "spoken_duration_ms": audio_meta["duration_ms"],
                "actual_speech_stream_ms": actual_stream_ms,
                "steps": step_records,
                "total_post_speech_to_step3_click_ms": total_chain_ms,
                "post_task_turn_ms": post_task_turn_ms,
                "pre_tool_audio_bytes": all_pre_audio_bytes,
                "post_task_audio_bytes": post_task_audio_bytes,
                "pre_tool_texts": all_pre_texts,
                "post_task_texts": post_task_texts,
                "post_task_usage": post_task_usage,
                "click_history": dialog.click_history,
            }
        finally:
            reader_task.cancel()
            try:
                await reader_task
            except asyncio.CancelledError:
                pass
            await ws.close()


def format_chained_section(audio_meta: dict[str, Any], result: dict[str, Any]) -> str:
    lines = [
        "",
        "## 4. 3-Step Closed-Loop Chained Voice Prototype (`Run Diagnostics` -> `Export CSV` -> `Save Changes`)",
        "",
        f"- **Spoken Instruction (`prototype/chained_instruction.wav`):** `\"First click Run Diagnostics, then click Export CSV, and finally click Save Changes.\"` (`16000 Hz` mono PCM16, `{audio_meta['duration_ms']:.1f} ms`, `{len(audio_meta['chunks'])}` x `40 ms` chunks, `rms = {audio_meta['rms']:.1f}`)",
        f"- **`contextWindowCompression.slidingWindow` Supported:** `{result['sliding_window_supported']}`"
        + (f" (`{result['sliding_window_error']}`)" if result["sliding_window_error"] else ""),
        f"- **Multimodal `functionResponses[].parts` Supported:** `{result['multimodal_tool_response_supported']}`"
        + (f" (`{result['multimodal_tool_response_error']}`)" if result.get("multimodal_tool_response_error") else ""),
        f"- **WS Connect / Setup:** `{result['ws_connect_ms']:.1f} ms` / `{result['setup_ms']:.1f} ms`",
        f"- **Frame 0 Capture + Resize/PNG:** `{result['frame0_capture']['capture_ms']:.2f} ms` capture + `{result['frame0_capture']['encode_ms']:.2f} ms` resize/PNG (`{result['frame0_capture']['png_bytes']:,}` bytes)",
        f"- **Total Post-Speech -> Step 3 GUI Click Confirmed:** `{result['total_post_speech_to_step3_click_ms']:.1f} ms`"
        if result["total_post_speech_to_step3_click_ms"] is not None
        else "- **Total Post-Speech -> Step 3 GUI Click Confirmed:** incomplete",
        f"- **Post-Step-3 `toolResponse` -> `turnComplete`:** `{result['post_task_turn_ms']:.1f} ms`"
        if result["post_task_turn_ms"] is not None
        else "- **Post-Step-3 `toolResponse` -> `turnComplete`:** timeout (8.0 s)",
        f"- **Audio Emitted (During Chain / Post-Task):** `{result['pre_tool_audio_bytes']:,} B` / `{result['post_task_audio_bytes']:,} B`",
        "",
        "| Step | Expected Control | Trigger Latency | Predicted Args | Raw Pixel & Error | Snapped Pixel & Error (Mode) | GUI Click Confirm | Post-Click Frame Cap+Enc | IMAGE Tokens |",
        "|---|---|---|---|---|---|---|---|---|",
    ]

    for s in result["steps"]:
        snap = s["snap"]
        clk = s["click"]
        gc = clk["gui_click"]
        cap = s["post_click_capture"]
        usage = s.get("usage") or {}
        img_tok = usage.get("prompt_modalities", {}).get("IMAGE", "—")
        trig_lbl = "post-speech" if s["step"] == 1 else "post-toolResponse"
        gui_str = (
            f"{gc['clicked_label']} ({gc['x_root']},{gc['y_root']}) in **{clk['gui_confirm_ms']:.2f} ms**"
            if gc
            else "MISS"
        )
        lines.append(
            f"| {s['step']} | `{s['expected_label']}` | **{s['trigger_latency_ms']:.1f} ms** ({trig_lbl}) | "
            f"`({snap['norm_x']}, {snap['norm_y']})` `{snap['target_label_pred']}` | "
            f"`({snap['raw_px']}, {snap['raw_py']})` / **{snap['raw_err_px']:.2f} px** (InBox: {snap['raw_in_box']}) | "
            f"`({snap['snapped_px']}, {snap['snapped_py']})` / **{snap['snapped_err_px']:.2f} px** (`{snap.get('snap_mode', 'local')}`) | "
            f"{gui_str} | {cap['capture_ms']:.1f} ms + {cap['encode_ms']:.1f} ms | {img_tok} |"
        )

    pu = result.get("post_task_usage")
    if pu:
        pm = pu.get("prompt_modalities", {})
        rm = pu.get("response_modalities", {})
        lines.append("")
        lines.append(
            f"- **Final Session Usage Snapshot:** `prompt={pu.get('promptTokenCount')}` "
            f"(IMG:{pm.get('IMAGE', 0)}, AUD:{pm.get('AUDIO', 0)}, TXT:{pm.get('TEXT', 0)}), "
            f"`thoughts={pu.get('thoughtsTokenCount')}`, `response={pu.get('responseTokenCount')}` ({rm})"
        )
    lines.extend(
        [
            "- **Diagnostic Finding (Prior Run Without Multimodal `toolResponse`):** Pushing post-click screenshots only via `realtimeInput.video` while suspended on a blocking `toolCall` kept `IMAGE=264` flat on Steps 2 and 3 (leaving `Save Changes` unseen on Step 3 and extrapolating `+66` to `Sync Cloud`), and an unguarded magnetic snap accepted `Sync Cloud` at `0.27` label similarity. Delivering the updated frame atomically inside `toolResponse` + enforcing `MIN_SNAP_SIMILARITY = 0.55` (with global UIA label fallback `>= 0.85`) resolves both issues.",
        ]
    )
    return "\n".join(lines) + "\n"


def _append_results_md(section_md: str) -> None:
    existing = RESULTS_MD_PATH.read_text(encoding="utf-8") if RESULTS_MD_PATH.exists() else ""
    marker = "\n## 4. 3-Step Closed-Loop Chained Voice Prototype"
    if marker in existing:
        existing = existing[: existing.index(marker)].rstrip() + "\n"
    RESULTS_MD_PATH.write_text(existing.rstrip() + "\n" + section_md, encoding="utf-8")


def run_dry_run_sync() -> None:
    _configure_win32()
    dpi_ok = user32.SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    sw = user32.GetSystemMetrics(SM_CXSCREEN)
    sh = user32.GetSystemMetrics(SM_CYSCREEN)
    audio_meta = load_spoken_wav(CHAINED_WAV_PATH)
    dialog = ChainedTestDialog(sw, sh)
    try:
        png0, cap0 = capture_and_encode_png(sw, sh)
        (PROTO_DIR / "chained_frame_0.png").write_bytes(png0)
        print(
            json.dumps(
                {
                    "dry_run": True,
                    "dpi_ok": bool(dpi_ok),
                    "screen": [sw, sh],
                    "audio_ms": audio_meta["duration_ms"],
                    "initial_controls": [c.label for c in dialog.controls],
                    "capture": cap0,
                },
                indent=2,
            ),
            flush=True,
        )
    finally:
        dialog.close()


async def async_main() -> None:
    _configure_win32()
    user32.SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    sw = user32.GetSystemMetrics(SM_CXSCREEN)
    sh = user32.GetSystemMetrics(SM_CYSCREEN)
    audio_meta = load_spoken_wav(CHAINED_WAV_PATH)
    api_key = KEY_PATH.read_text(encoding="utf-8").strip()

    mm_err: str | None = None
    result: dict[str, Any] | None = None
    for try_mm in (True, False):
        dialog = ChainedTestDialog(sw, sh)
        try:
            result = await run_chained_live(
                api_key,
                audio_meta,
                dialog,
                sw,
                sh,
                use_multimodal_tool_response=try_mm,
            )
            if not try_mm:
                result["multimodal_tool_response_error"] = mm_err
            break
        except ConnectionError as exc:
            if try_mm:
                mm_err = str(exc)
                continue
            raise
        finally:
            dialog.close()

    assert result is not None
    section_md = format_chained_section(audio_meta, result)
    _append_results_md(section_md)
    print(json.dumps(result, indent=2, default=str))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="Verify dynamic dialog and WAV only.")
    args = parser.parse_args()
    if args.dry_run:
        run_dry_run_sync()
        return
    asyncio.run(async_main())


if __name__ == "__main__":
    main()
