"""End-to-end Windows prototype:
Spoken WAV instruction -> live desktop GDI capture -> gemini-4-live WebSocket
-> coordinate normalization + Layer 2 magnetic snap -> Win32 SendInput click
-> Tkinter GUI click verification.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import ctypes
from ctypes import wintypes
from dataclasses import dataclass
import difflib
import json
import math
from pathlib import Path
import struct
import time
import tkinter as tk
from typing import Any
import wave
import zlib

import aiohttp
import numpy as np


ROOT_DIR = Path(__file__).resolve().parent.parent
PROTO_DIR = Path(__file__).resolve().parent
KEY_PATH = ROOT_DIR / "creds" / "gemini-api-key.txt"
WAV_PATH = PROTO_DIR / "instruction.wav"
CAPTURED_PNG_PATH = PROTO_DIR / "captured_desktop.png"
RESULTS_MD_PATH = PROTO_DIR / "PROTOTYPE_RESULTS.md"

TARGET_WIDTH = 1280
TARGET_HEIGHT = 720
MAGNETIC_SNAP_RADIUS_PX = 48.0
CHUNK_MS = 40
SAMPLE_RATE = 16000
CHUNK_SAMPLES = SAMPLE_RATE * CHUNK_MS // 1000  # 640 samples
CHUNK_BYTES = CHUNK_SAMPLES * 2                 # 1280 bytes (PCM16 mono)

WS_ENDPOINT = (
    "wss://generativelanguage.googleapis.com/ws/"
    "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
)
MODEL_NAME = "models/gemini-4-live"


# ---------------------------------------------------------------------------
# Win32 DPI, GDI screen capture, and SendInput bindings
# ---------------------------------------------------------------------------

user32 = ctypes.WinDLL("user32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)

DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = ctypes.c_void_p(-4)
SM_CXSCREEN = 0
SM_CYSCREEN = 1
SRCCOPY = 0x00CC0020
BI_RGB = 0
DIB_RGB_COLORS = 0

INPUT_MOUSE = 0
MOUSEEVENTF_MOVE = 0x0001
MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004
MOUSEEVENTF_ABSOLUTE = 0x8000


class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [
        ("biSize", ctypes.c_uint32),
        ("biWidth", ctypes.c_int32),
        ("biHeight", ctypes.c_int32),
        ("biPlanes", ctypes.c_uint16),
        ("biBitCount", ctypes.c_uint16),
        ("biCompression", ctypes.c_uint32),
        ("biSizeImage", ctypes.c_uint32),
        ("biXPelsPerMeter", ctypes.c_int32),
        ("biYPelsPerMeter", ctypes.c_int32),
        ("biClrUsed", ctypes.c_uint32),
        ("biClrImportant", ctypes.c_uint32),
    ]


class MOUSEINPUT(ctypes.Structure):
    _fields_ = [
        ("dx", wintypes.LONG),
        ("dy", wintypes.LONG),
        ("mouseData", wintypes.DWORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_size_t),
    ]


class KEYBDINPUT(ctypes.Structure):
    _fields_ = [
        ("wVk", wintypes.WORD),
        ("wScan", wintypes.WORD),
        ("dwFlags", wintypes.DWORD),
        ("time", wintypes.DWORD),
        ("dwExtraInfo", ctypes.c_size_t),
    ]


class HARDWAREINPUT(ctypes.Structure):
    _fields_ = [
        ("uMsg", wintypes.DWORD),
        ("wParamL", wintypes.WORD),
        ("wParamH", wintypes.WORD),
    ]


class INPUT(ctypes.Structure):
    class _U(ctypes.Union):
        _fields_ = [
            ("mi", MOUSEINPUT),
            ("ki", KEYBDINPUT),
            ("hi", HARDWAREINPUT),
        ]

    _fields_ = [
        ("type", wintypes.DWORD),
        ("u", _U),
    ]


def _configure_win32() -> None:
    user32.SetProcessDpiAwarenessContext.argtypes = [ctypes.c_void_p]
    user32.SetProcessDpiAwarenessContext.restype = wintypes.BOOL
    user32.GetSystemMetrics.argtypes = [ctypes.c_int]
    user32.GetSystemMetrics.restype = ctypes.c_int
    user32.GetDC.argtypes = [wintypes.HWND]
    user32.GetDC.restype = wintypes.HDC
    user32.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
    user32.ReleaseDC.restype = ctypes.c_int
    user32.GetCursorPos.argtypes = [ctypes.POINTER(wintypes.POINT)]
    user32.GetCursorPos.restype = wintypes.BOOL
    user32.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
    user32.SetCursorPos.restype = wintypes.BOOL
    user32.SendInput.argtypes = [wintypes.UINT, ctypes.POINTER(INPUT), ctypes.c_int]
    user32.SendInput.restype = wintypes.UINT

    gdi32.CreateCompatibleDC.argtypes = [wintypes.HDC]
    gdi32.CreateCompatibleDC.restype = wintypes.HDC
    gdi32.CreateCompatibleBitmap.argtypes = [wintypes.HDC, ctypes.c_int, ctypes.c_int]
    gdi32.CreateCompatibleBitmap.restype = wintypes.HBITMAP
    gdi32.SelectObject.argtypes = [wintypes.HDC, wintypes.HGDIOBJ]
    gdi32.SelectObject.restype = wintypes.HGDIOBJ
    gdi32.BitBlt.argtypes = [
        wintypes.HDC, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
        wintypes.HDC, ctypes.c_int, ctypes.c_int, wintypes.DWORD,
    ]
    gdi32.BitBlt.restype = wintypes.BOOL
    gdi32.GetDIBits.argtypes = [
        wintypes.HDC, wintypes.HBITMAP, wintypes.UINT, wintypes.UINT,
        ctypes.c_void_p, ctypes.c_void_p, wintypes.UINT,
    ]
    gdi32.GetDIBits.restype = ctypes.c_int
    gdi32.DeleteObject.argtypes = [wintypes.HGDIOBJ]
    gdi32.DeleteObject.restype = wintypes.BOOL
    gdi32.DeleteDC.argtypes = [wintypes.HDC]
    gdi32.DeleteDC.restype = wintypes.BOOL


# ---------------------------------------------------------------------------
# UI Controls & Tkinter Dialog
# ---------------------------------------------------------------------------

@dataclass
class ControlBox:
    label: str
    x: int
    y: int
    w: int
    h: int

    @property
    def cx(self) -> int:
        return self.x + self.w // 2

    @property
    def cy(self) -> int:
        return self.y + self.h // 2

    def contains(self, px: float, py: float) -> bool:
        return self.x <= px < self.x + self.w and self.y <= py < self.y + self.h

    def rect_distance(self, px: float, py: float) -> float:
        dx = max(self.x - px, 0.0, px - (self.x + self.w))
        dy = max(self.y - py, 0.0, py - (self.y + self.h))
        return math.hypot(dx, dy)


class DesktopTestDialog:
    """Realistic ~780x460 native desktop dialog with 9 small ~105x30 controls."""

    TOP_LABELS = ["New Project", "Import JSON", "Run Diagnostics", "Export CSV", "Sync Cloud"]
    BOTTOM_LABELS = ["Preferences", "Clear Cache", "Save Changes", "Cancel"]

    def __init__(self, screen_w: int, screen_h: int) -> None:
        self.width = 780
        self.height = 460
        pos_x = max(0, (screen_w - self.width) // 2)
        pos_y = max(0, (screen_h - self.height) // 2)

        self.root = tk.Tk()
        self.root.title("Skydive Data Studio - Workspace Manager")
        self.root.geometry(f"{self.width}x{self.height}+{pos_x}+{pos_y}")
        self.root.resizable(False, False)
        self.root.configure(bg="#F3F4F6")
        self.root.attributes("-topmost", True)

        self.buttons: dict[str, tk.Button] = {}
        self.controls: list[ControlBox] = []
        self.last_click: dict[str, Any] | None = None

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

        # Top toolbar: 5 realistic 105x30 buttons (uniform neutral style)
        toolbar = tk.Frame(self.root, bg="#F3F4F6")
        toolbar.place(x=0, y=45, width=self.width, height=52)
        for idx, label in enumerate(self.TOP_LABELS):
            self._make_button(toolbar, label, x=24 + idx * 124, y=12, w=105, h=30)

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

        self.status_var = tk.StringVar(value="Status: Ready — 1,420 records loaded")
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

        # Bottom action bar: 4 realistic 105x30 buttons
        tk.Frame(self.root, bg="#E5E7EB", height=1).place(x=0, y=398, width=self.width, height=1)
        footer = tk.Frame(self.root, bg="#F3F4F6")
        footer.place(x=0, y=399, width=self.width, height=61)
        bottom_xs = [24, 148, 527, 651]
        for label, bx in zip(self.BOTTOM_LABELS, bottom_xs):
            self._make_button(footer, label, x=bx, y=14, w=105, h=30)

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
        self.last_click = {
            "clicked_label": label,
            "x_root": int(event.x_root),
            "y_root": int(event.y_root),
            "t_gui_clicked": t_now,
        }
        self.status_var.set(f"Status: Clicked '{label}' at ({event.x_root}, {event.y_root})")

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
        self.status_var.set("Status: Ready — 1,420 records loaded")
        self.root.update()

    def pump(self) -> None:
        self.root.update()

    def close(self) -> None:
        try:
            self.root.destroy()
        except tk.TclError:
            pass


# ---------------------------------------------------------------------------
# GDI Screen Capture, NumPy 1280x720 Resize, and In-Memory PNG Encode
# ---------------------------------------------------------------------------

def capture_monitor_bgra(sw: int, sh: int) -> tuple[np.ndarray, float]:
    t0 = time.perf_counter()
    hdc_screen = user32.GetDC(None)
    hdc_mem = gdi32.CreateCompatibleDC(hdc_screen)
    hbmp = gdi32.CreateCompatibleBitmap(hdc_screen, sw, sh)
    old_obj = gdi32.SelectObject(hdc_mem, hbmp)
    try:
        ok = gdi32.BitBlt(hdc_mem, 0, 0, sw, sh, hdc_screen, 0, 0, SRCCOPY)
        if not ok:
            raise OSError(f"BitBlt failed with winerr={ctypes.get_last_error()}")

        bmi = BITMAPINFOHEADER(
            biSize=ctypes.sizeof(BITMAPINFOHEADER),
            biWidth=sw,
            biHeight=-sh,  # top-down scanlines
            biPlanes=1,
            biBitCount=32,
            biCompression=BI_RGB,
        )
        bgra = np.empty((sh, sw, 4), dtype=np.uint8)
        rows = gdi32.GetDIBits(
            hdc_mem,
            hbmp,
            0,
            sh,
            bgra.ctypes.data,
            ctypes.byref(bmi),
            DIB_RGB_COLORS,
        )
        if rows == 0:
            raise OSError(f"GetDIBits failed with winerr={ctypes.get_last_error()}")
    finally:
        gdi32.SelectObject(hdc_mem, old_obj)
        gdi32.DeleteObject(hbmp)
        gdi32.DeleteDC(hdc_mem)
        user32.ReleaseDC(None, hdc_screen)

    capture_ms = (time.perf_counter() - t0) * 1000.0
    return bgra, capture_ms


def resize_bgra_to_rgb_1280x720(bgra: np.ndarray) -> np.ndarray:
    sh, sw, _ = bgra.shape
    dw, dh = TARGET_WIDTH, TARGET_HEIGHT
    if sh == dh and sw == dw:
        return np.ascontiguousarray(bgra[:, :, 2::-1])

    # Exact 3:2 strided linear blend on 1920x1080 -> 1280x720 (sharp, fast, anti-aliased text)
    if sh * 2 == dh * 3 and sw * 2 == dw * 3:
        bgr = bgra[:, :, :3]
        v0 = bgr[0::3].astype(np.uint16)
        v1 = bgr[1::3].astype(np.uint16)
        v2 = bgr[2::3].astype(np.uint16)
        tmp = np.empty((dh, sw, 3), dtype=np.uint16)
        tmp[0::2] = (v0 * 3 + v1 + 2) >> 2
        tmp[1::2] = (v1 + v2 * 3 + 2) >> 2

        h0 = tmp[:, 0::3]
        h1 = tmp[:, 1::3]
        h2 = tmp[:, 2::3]
        out_bgr = np.empty((dh, dw, 3), dtype=np.uint8)
        out_bgr[:, 0::2] = (h0 * 3 + h1 + 2) >> 2
        out_bgr[:, 1::2] = (h1 + h2 * 3 + 2) >> 2
        return np.ascontiguousarray(out_bgr[:, :, ::-1])

    # General separable bilinear fallback for arbitrary monitor sizes
    bgr = bgra[:, :, :3]
    y_pos = np.clip((np.arange(dh, dtype=np.float32) + 0.5) * (sh / dh) - 0.5, 0, sh - 1)
    y0 = np.floor(y_pos).astype(np.intp)
    y1 = np.minimum(y0 + 1, sh - 1)
    wy = (y_pos - y0)[:, None, None]
    tmp = bgr[y0] * (1.0 - wy) + bgr[y1] * wy

    x_pos = np.clip((np.arange(dw, dtype=np.float32) + 0.5) * (sw / dw) - 0.5, 0, sw - 1)
    x0 = np.floor(x_pos).astype(np.intp)
    x1 = np.minimum(x0 + 1, sw - 1)
    wx = (x_pos - x0)[None, :, None]
    out_bgr = np.clip(np.rint(tmp[:, x0] * (1.0 - wx) + tmp[:, x1] * wx), 0, 255).astype(np.uint8)
    return np.ascontiguousarray(out_bgr[:, :, ::-1])


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    return (
        struct.pack(">I", len(data))
        + tag
        + data
        + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    )


def encode_rgb_png(rgb: np.ndarray, compress_level: int = 1) -> bytes:
    h, w, _ = rgb.shape
    raw = np.zeros((h, w * 3 + 1), dtype=np.uint8)
    raw[:, 1:] = rgb.reshape(h, w * 3)
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    idat = zlib.compress(raw.tobytes(), compress_level)
    return b"\x89PNG\r\n\x1a\n" + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", idat) + _png_chunk(b"IEND", b"")


def capture_and_encode_png(sw: int, sh: int) -> tuple[bytes, dict[str, float]]:
    bgra, capture_ms = capture_monitor_bgra(sw, sh)
    t_resize0 = time.perf_counter()
    rgb = resize_bgra_to_rgb_1280x720(bgra)
    t_png0 = time.perf_counter()
    png_bytes = encode_rgb_png(rgb, compress_level=1)
    t_end = time.perf_counter()

    resize_ms = (t_png0 - t_resize0) * 1000.0
    png_ms = (t_end - t_png0) * 1000.0
    encode_ms = (t_end - t_resize0) * 1000.0
    metrics = {
        "capture_ms": capture_ms,
        "resize_ms": resize_ms,
        "png_ms": png_ms,
        "encode_ms": encode_ms,
        "png_bytes": len(png_bytes),
    }
    return png_bytes, metrics


# ---------------------------------------------------------------------------
# Coordinate Normalization, Layer 2 Magnetic Snap, and Win32 SendInput
# ---------------------------------------------------------------------------

MIN_SNAP_SIMILARITY = 0.55
GLOBAL_LABEL_MIN_SIMILARITY = 0.85


def _label_similarity(q_label: str, c_label: str) -> float:
    if not q_label:
        return 0.0
    sim = difflib.SequenceMatcher(None, q_label, c_label).ratio()
    if q_label == c_label or q_label in c_label or c_label in q_label:
        sim = max(sim, 0.95)
    return sim


def normalize_and_snap(
    norm_x: int | float,
    norm_y: int | float,
    target_label: str,
    controls: list[ControlBox],
    true_target: ControlBox,
    sw: int,
    sh: int,
) -> dict[str, Any]:
    raw_px_f = float(norm_x) * sw / 1000.0
    raw_py_f = float(norm_y) * sh / 1000.0
    raw_px = int(round(raw_px_f))
    raw_py = int(round(raw_py_f))
    raw_err_px = math.hypot(raw_px_f - true_target.cx, raw_py_f - true_target.cy)
    raw_in_box = true_target.contains(raw_px, raw_py)

    # Layer 2 Magnetic Snap: candidate controls within MAGNETIC_SNAP_RADIUS_PX
    q_label = (target_label or "").strip().lower()
    candidates: list[tuple[float, float, float, ControlBox]] = []
    for ctrl in controls:
        r_dist = ctrl.rect_distance(raw_px_f, raw_py_f)
        if r_dist <= MAGNETIC_SNAP_RADIUS_PX:
            c_label = ctrl.label.strip().lower()
            sim = _label_similarity(q_label, c_label)
            if not q_label or sim >= MIN_SNAP_SIMILARITY:
                score = sim * 2.0 - (r_dist / MAGNETIC_SNAP_RADIUS_PX) * 0.5
                candidates.append((score, sim, r_dist, ctrl))

    if candidates:
        candidates.sort(key=lambda item: item[0], reverse=True)
        _, best_sim, best_rdist, snapped_ctrl = candidates[0]
        snap_x, snap_y = snapped_ctrl.cx, snapped_ctrl.cy
        snap_label = snapped_ctrl.label
        snap_applied = True
        snap_mode = "local_magnetic"
    else:
        # Global foreground UIA label fallback when local snap had no valid match
        global_matches: list[tuple[float, float, float, ControlBox]] = []
        if q_label:
            for ctrl in controls:
                c_label = ctrl.label.strip().lower()
                sim = _label_similarity(q_label, c_label)
                if sim >= GLOBAL_LABEL_MIN_SIMILARITY:
                    center_dist = math.hypot(ctrl.cx - raw_px_f, ctrl.cy - raw_py_f)
                    global_matches.append((sim, -center_dist, ctrl.rect_distance(raw_px_f, raw_py_f), ctrl))
        if global_matches:
            global_matches.sort(key=lambda item: (item[0], item[1]), reverse=True)
            best_sim, _, best_rdist, snapped_ctrl = global_matches[0]
            snap_x, snap_y = snapped_ctrl.cx, snapped_ctrl.cy
            snap_label = snapped_ctrl.label
            snap_applied = True
            snap_mode = "global_uia_label"
        else:
            best_sim = 0.0
            best_rdist = -1.0
            snap_x, snap_y = raw_px, raw_py
            snap_label = ""
            snap_applied = False
            snap_mode = "raw_fallback"

    snapped_err_px = math.hypot(snap_x - true_target.cx, snap_y - true_target.cy)
    snapped_in_box = true_target.contains(snap_x, snap_y)

    return {
        "norm_x": norm_x,
        "norm_y": norm_y,
        "target_label_pred": target_label,
        "raw_px": raw_px,
        "raw_py": raw_py,
        "raw_px_f": raw_px_f,
        "raw_py_f": raw_py_f,
        "raw_err_px": raw_err_px,
        "raw_in_box": raw_in_box,
        "snap_applied": snap_applied,
        "snap_mode": snap_mode,
        "snap_label": snap_label,
        "snap_similarity": best_sim,
        "snap_rect_dist_px": best_rdist,
        "snapped_px": snap_x,
        "snapped_py": snap_y,
        "snapped_err_px": snapped_err_px,
        "snapped_in_box": snapped_in_box,
    }


def sendinput_click_and_verify(
    click_x: int,
    click_y: int,
    sw: int,
    sh: int,
    dialog: DesktopTestDialog,
    pump_timeout_s: float = 0.10,
) -> dict[str, Any]:
    dialog.reset_click()
    orig_pt = wintypes.POINT()
    user32.GetCursorPos(ctypes.byref(orig_pt))

    ax = int((click_x + 0.5) * 65536.0 / sw)
    ay = int((click_y + 0.5) * 65536.0 / sh)

    events = (INPUT * 3)()
    events[0].type = INPUT_MOUSE
    events[0].u.mi = MOUSEINPUT(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, 0, 0)
    events[1].type = INPUT_MOUSE
    events[1].u.mi = MOUSEINPUT(0, 0, 0, MOUSEEVENTF_LEFTDOWN, 0, 0)
    events[2].type = INPUT_MOUSE
    events[2].u.mi = MOUSEINPUT(0, 0, 0, MOUSEEVENTF_LEFTUP, 0, 0)

    t_inject = time.perf_counter()
    try:
        sent = user32.SendInput(3, events, ctypes.sizeof(INPUT))
        err = ctypes.get_last_error() if sent != 3 else 0

        cur_pt = wintypes.POINT()
        user32.GetCursorPos(ctypes.byref(cur_pt))

        deadline = t_inject + pump_timeout_s
        while time.perf_counter() < deadline:
            dialog.pump()
            if dialog.last_click is not None:
                break
            time.sleep(0.001)
    finally:
        user32.SetCursorPos(orig_pt.x, orig_pt.y)
        dialog.pump()

    rec = dialog.last_click
    gui_confirm_ms = ((rec["t_gui_clicked"] - t_inject) * 1000.0) if rec else None
    return {
        "sendinput_count": sent,
        "sendinput_err": err,
        "cursor_at_click": (cur_pt.x, cur_pt.y),
        "orig_cursor_restored": (orig_pt.x, orig_pt.y),
        "gui_click": rec,
        "gui_confirm_ms": gui_confirm_ms,
    }


# ---------------------------------------------------------------------------
# Audio Loading & Verification
# ---------------------------------------------------------------------------

def load_spoken_wav(wav_path: Path) -> dict[str, Any]:
    with wave.open(str(wav_path), "rb") as wf:
        ch = wf.getnchannels()
        sw_bytes = wf.getsampwidth()
        sr = wf.getframerate()
        nframes = wf.getnframes()
        raw_bytes = wf.readframes(nframes)

    if ch != 1 or sw_bytes != 2 or sr != SAMPLE_RATE:
        raise ValueError(f"Expected 16kHz mono PCM16, got ch={ch}, width={sw_bytes}, sr={sr}")

    pcm = np.frombuffer(raw_bytes, dtype=np.int16)
    rms = float(np.sqrt(np.mean(pcm.astype(np.float64) ** 2)))
    peak = int(np.max(np.abs(pcm)))
    nz = np.where(pcm != 0)[0]
    speech_end_sample = int(nz[-1]) + 1 if len(nz) else len(pcm)

    chunks: list[bytes] = []
    for off in range(0, len(raw_bytes), CHUNK_BYTES):
        blk = raw_bytes[off : off + CHUNK_BYTES]
        if len(blk) < CHUNK_BYTES:
            blk = blk + b"\x00" * (CHUNK_BYTES - len(blk))
        chunks.append(blk)

    return {
        "nframes": nframes,
        "duration_ms": nframes * 1000.0 / sr,
        "speech_end_ms": speech_end_sample * 1000.0 / sr,
        "rms": rms,
        "peak": peak,
        "chunks": chunks,
    }


# ---------------------------------------------------------------------------
# Gemini Live WebSocket Trials
# ---------------------------------------------------------------------------

def _build_setup_payload(client_vad: bool) -> dict[str, Any]:
    setup: dict[str, Any] = {
        "model": MODEL_NAME,
        "generationConfig": {
            "responseModalities": ["AUDIO"],
        },
        "systemInstruction": {
            "parts": [
                {
                    "text": (
                        "You are a desktop GUI automation agent. Listen to the user's spoken "
                        "instruction and examine the desktop screen image. Immediately call the "
                        "click tool with normalized coordinates [0..1000] across the entire "
                        "captured desktop image (x=0..1000 left-to-right, y=0..1000 top-to-bottom) "
                        "and the exact target_label of the UI control. Act silently without "
                        "speaking before calling the tool."
                    )
                }
            ]
        },
        "tools": [
            {
                "functionDeclarations": [
                    {
                        "name": "click",
                        "description": "Click a UI element on the screen using normalized [0..1000] coordinates.",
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
                                    "description": "Exact label text of the target UI control.",
                                },
                            },
                            "required": ["x", "y", "target_label"],
                        },
                    }
                ]
            }
        ],
    }
    if client_vad:
        setup["realtimeInputConfig"] = {
            "automaticActivityDetection": {
                "disabled": True,
            }
        }
    return {"setup": setup}


def _parse_usage(usage: dict[str, Any]) -> dict[str, Any]:
    def _by_mod(details: list[dict[str, Any]] | None) -> dict[str, int]:
        out: dict[str, int] = {}
        for item in details or []:
            mod = str(item.get("modality", "UNKNOWN"))
            out[mod] = out.get(mod, 0) + int(item.get("tokenCount", 0))
        return out

    return {
        "promptTokenCount": usage.get("promptTokenCount"),
        "responseTokenCount": usage.get("responseTokenCount"),
        "thoughtsTokenCount": usage.get("thoughtsTokenCount"),
        "totalTokenCount": usage.get("totalTokenCount"),
        "prompt_modalities": _by_mod(usage.get("promptTokensDetails")),
        "response_modalities": _by_mod(usage.get("responseTokensDetails")),
    }


def _decode_ws_msg(msg: aiohttp.WSMessage) -> dict[str, Any]:
    if msg.type == aiohttp.WSMsgType.TEXT:
        return json.loads(msg.data)
    if msg.type == aiohttp.WSMsgType.BINARY:
        return json.loads(msg.data.decode("utf-8"))
    if msg.type in (aiohttp.WSMsgType.CLOSE, aiohttp.WSMsgType.CLOSED, aiohttp.WSMsgType.ERROR):
        raise ConnectionError(f"WebSocket closed/error: type={msg.type}, data={msg.data}, extra={msg.extra}")
    return {}


async def _sleep_until_with_pump(deadline: float, dialog: DesktopTestDialog) -> None:
    while True:
        rem = deadline - time.perf_counter()
        if rem <= 0:
            break
        dialog.pump()
        await asyncio.sleep(min(rem, 0.008))


async def run_live_trial(
    mode_name: str,
    client_vad: bool,
    api_key: str,
    png_b64: str,
    audio_chunks: list[bytes],
    dialog: DesktopTestDialog,
    sw: int,
    sh: int,
) -> dict[str, Any]:
    true_target = dialog.get_control("Export CSV")
    url = f"{WS_ENDPOINT}?key={api_key}"

    timeout = aiohttp.ClientTimeout(total=30)
    t_ws_start = time.perf_counter()
    async with aiohttp.ClientSession(timeout=timeout) as session:
        async with session.ws_connect(url, max_msg_size=16 * 1024 * 1024) as ws:
            ws_connect_ms = (time.perf_counter() - t_ws_start) * 1000.0

            # 1. Setup handshake
            t_setup0 = time.perf_counter()
            await ws.send_json(_build_setup_payload(client_vad=client_vad))
            while True:
                msg = await ws.receive()
                data = _decode_ws_msg(msg)
                if "setupComplete" in data:
                    break
            setup_ms = (time.perf_counter() - t_setup0) * 1000.0

            # 2. Push warm 1280x720 desktop frame and settle 300ms
            await ws.send_json(
                {
                    "realtimeInput": {
                        "video": {
                            "mimeType": "image/png",
                            "data": png_b64,
                        }
                    }
                }
            )
            await _sleep_until_with_pump(time.perf_counter() + 0.300, dialog)

            # 3. Stream spoken audio chunks at real-time 40ms cadence
            if client_vad:
                await ws.send_json({"realtimeInput": {"activityStart": {}}})

            pre_tool_audio_bytes = 0
            post_tool_audio_bytes = 0
            pre_tool_texts: list[str] = []
            post_tool_texts: list[str] = []
            usage_snapshots: list[dict[str, Any]] = []
            tool_call_info: dict[str, Any] | None = None
            t_tool_call: float | None = None
            stop_silence = False
            silence_chunks_sent = 0
            t_speech_end = 0.0

            async def _recv_until_tool_call() -> None:
                nonlocal pre_tool_audio_bytes, tool_call_info, t_tool_call, stop_silence
                while True:
                    msg = await ws.receive()
                    data = _decode_ws_msg(msg)
                    if "usageMetadata" in data:
                        usage_snapshots.append({"phase": "pre_tool", **_parse_usage(data["usageMetadata"])})
                    if "serverContent" in data:
                        sc = data["serverContent"]
                        mt = sc.get("modelTurn", {})
                        for part in mt.get("parts", []):
                            if "inlineData" in part and "data" in part["inlineData"]:
                                pre_tool_audio_bytes += len(base64.b64decode(part["inlineData"]["data"]))
                            if "text" in part:
                                pre_tool_texts.append(part["text"])
                    if "toolCall" in data:
                        t_tool_call = time.perf_counter()
                        stop_silence = True
                        fcs = data["toolCall"].get("functionCalls", [])
                        if fcs:
                            tool_call_info = fcs[0]
                        return

            recv_task = asyncio.create_task(_recv_until_tool_call())

            t_stream0 = time.perf_counter()
            for idx, chunk in enumerate(audio_chunks):
                if stop_silence:
                    break
                b64_aud = base64.b64encode(chunk).decode("ascii")
                await ws.send_json(
                    {
                        "realtimeInput": {
                            "audio": {
                                "mimeType": f"audio/pcm;rate={SAMPLE_RATE}",
                                "data": b64_aud,
                            }
                        }
                    }
                )
                target_t = t_stream0 + (idx + 1) * (CHUNK_MS / 1000.0)
                await _sleep_until_with_pump(target_t, dialog)

            t_speech_end = time.perf_counter()
            actual_stream_ms = (t_speech_end - t_stream0) * 1000.0

            if client_vad:
                await ws.send_json({"realtimeInput": {"activityEnd": {}}})
                await asyncio.wait_for(recv_task, timeout=12.0)
            else:
                silence_b64 = base64.b64encode(b"\x00" * CHUNK_BYTES).decode("ascii")
                sil_idx = 0
                sil_t0 = time.perf_counter()
                while not stop_silence and (time.perf_counter() - t_speech_end) < 12.0:
                    await ws.send_json(
                        {
                            "realtimeInput": {
                                "audio": {
                                    "mimeType": f"audio/pcm;rate={SAMPLE_RATE}",
                                    "data": silence_b64,
                                }
                            }
                        }
                    )
                    silence_chunks_sent += 1
                    sil_idx += 1
                    await _sleep_until_with_pump(sil_t0 + sil_idx * (CHUNK_MS / 1000.0), dialog)
                    if recv_task.done():
                        break
                await asyncio.wait_for(recv_task, timeout=2.0)

            assert t_tool_call is not None and tool_call_info is not None
            post_speech_to_tool_ms = (t_tool_call - t_speech_end) * 1000.0

            args = tool_call_info.get("args", {})
            norm_x = args.get("x", 0)
            norm_y = args.get("y", 0)
            pred_label = str(args.get("target_label", ""))

            # 4. Normalize + Layer 2 Magnetic Snap + Real Win32 SendInput Click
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
                dialog=dialog,
            )

            # 5. Send toolResponse and measure post-tool completion + audio emitted
            clicked_lbl = (
                click_res["gui_click"]["clicked_label"]
                if click_res["gui_click"]
                else snap_res["snap_label"] or pred_label
            )
            t_resp0 = time.perf_counter()
            await ws.send_json(
                {
                    "toolResponse": {
                        "functionResponses": [
                            {
                                "id": tool_call_info.get("id", ""),
                                "name": tool_call_info.get("name", "click"),
                                "response": {
                                    "status": "ok",
                                    "clicked": clicked_lbl,
                                },
                            }
                        ]
                    }
                }
            )

            t_turn_complete: float | None = None
            while (time.perf_counter() - t_resp0) < 10.0:
                try:
                    msg = await asyncio.wait_for(ws.receive(), timeout=2.0)
                except asyncio.TimeoutError:
                    break
                data = _decode_ws_msg(msg)
                if "usageMetadata" in data:
                    usage_snapshots.append({"phase": "post_tool", **_parse_usage(data["usageMetadata"])})
                if "serverContent" in data:
                    sc = data["serverContent"]
                    mt = sc.get("modelTurn", {})
                    for part in mt.get("parts", []):
                        if "inlineData" in part and "data" in part["inlineData"]:
                            post_tool_audio_bytes += len(base64.b64decode(part["inlineData"]["data"]))
                        if "text" in part:
                            post_tool_texts.append(part["text"])
                    if sc.get("turnComplete"):
                        t_turn_complete = time.perf_counter()
                        break

            post_tool_turn_ms = (
                (t_turn_complete - t_resp0) * 1000.0 if t_turn_complete is not None else None
            )

            return {
                "mode": mode_name,
                "client_vad": client_vad,
                "ws_connect_ms": ws_connect_ms,
                "setup_ms": setup_ms,
                "actual_speech_stream_ms": actual_stream_ms,
                "silence_chunks_sent": silence_chunks_sent,
                "silence_ms_sent": silence_chunks_sent * CHUNK_MS,
                "post_speech_to_tool_ms": post_speech_to_tool_ms,
                "tool_call": tool_call_info,
                "snap": snap_res,
                "click": click_res,
                "post_tool_turn_ms": post_tool_turn_ms,
                "pre_tool_audio_bytes": pre_tool_audio_bytes,
                "post_tool_audio_bytes": post_tool_audio_bytes,
                "pre_tool_texts": pre_tool_texts,
                "post_tool_texts": post_tool_texts,
                "usage_snapshots": usage_snapshots,
            }


def _summarize_usage(snapshots: list[dict[str, Any]], phase: str) -> dict[str, Any]:
    filtered = [s for s in snapshots if s["phase"] == phase]
    return filtered[-1] if filtered else {}


def format_results_markdown(
    sw: int,
    sh: int,
    audio_meta: dict[str, Any],
    cap_metrics: dict[str, float],
    target: ControlBox,
    controls: list[ControlBox],
    trials: list[dict[str, Any]],
) -> str:
    lines = [
        "# Audio-to-Click End-to-End Prototype Results",
        "",
        "Measured on local Windows host (`1920x1080` Per-Monitor DPI v2) against `models/gemini-4-live` (`BidiGenerateContent` WebSocket) with **zero text prompt in `clientContent`** (spoken audio + live desktop screenshot only).",
        "",
        "## 1. Local Pipeline & Asset Verification",
        "",
        f"- **Display / DPI:** `{sw}x{sh}` primary monitor (`SetProcessDpiAwarenessContext(-4)` = Per-Monitor DPI v2)",
        f"- **Target Control (`Export CSV`):** box `({target.x}, {target.y})` -> `({target.x + target.w}, {target.y + target.h})`, size `{target.w}x{target.h} px`, center `({target.cx}, {target.cy})`",
        f"- **All 9 UI Controls (`105x30 px`):** " + ", ".join(f"`{c.label}` ({c.x},{c.y})" for c in controls),
        f"- **Spoken WAV (`prototype/instruction.wav`):** `16000 Hz` mono PCM16, `{audio_meta['duration_ms']:.1f} ms` (`{len(audio_meta['chunks'])}` x `40 ms` chunks), last non-zero sample at `{audio_meta['speech_end_ms']:.2f} ms`, `rms = {audio_meta['rms']:.1f}`, `peak = {audio_meta['peak']}`",
        f"- **Screen Capture (`BitBlt` + `GetDIBits`):** `{cap_metrics['capture_ms']:.2f} ms`",
        f"- **Resize (`1920x1080 -> 1280x720` NumPy) + PNG Encode:** `{cap_metrics['encode_ms']:.2f} ms` (`resize {cap_metrics['resize_ms']:.2f} ms` + `zlib level=1 {cap_metrics['png_ms']:.2f} ms`, `{cap_metrics['png_bytes']:,}` bytes, saved to `prototype/captured_desktop.png`)",
        "",
        "## 2. Trial Comparison (Client VAD vs. Server Automatic VAD)",
        "",
        "| Metric | Trial A (Client-Driven VAD) | Trial B (Server Automatic VAD) |",
        "|---|---|---|",
    ]

    ta, tb = trials[0], trials[1]
    ua_pre = _summarize_usage(ta["usage_snapshots"], "pre_tool")
    ub_pre = _summarize_usage(tb["usage_snapshots"], "pre_tool")
    ua_post = _summarize_usage(ta["usage_snapshots"], "post_tool")
    ub_post = _summarize_usage(tb["usage_snapshots"], "post_tool")

    def _tok_str(u: dict[str, Any]) -> str:
        if not u:
            return "—"
        pm = u.get("prompt_modalities", {})
        return (
            f"prompt={u.get('promptTokenCount')} "
            f"(IMG:{pm.get('IMAGE', 0)}, AUD:{pm.get('AUDIO', 0)}, TXT:{pm.get('TEXT', 0)}), "
            f"thoughts={u.get('thoughtsTokenCount')}, resp={u.get('responseTokenCount')}"
        )

    def _row(label: str, a_val: str, b_val: str) -> None:
        lines.append(f"| **{label}** | {a_val} | {b_val} |")

    _row("WS Connect / Setup", f"{ta['ws_connect_ms']:.1f} ms / {ta['setup_ms']:.1f} ms", f"{tb['ws_connect_ms']:.1f} ms / {tb['setup_ms']:.1f} ms")
    _row("Spoken Stream Duration", f"{ta['actual_speech_stream_ms']:.1f} ms", f"{tb['actual_speech_stream_ms']:.1f} ms")
    _row("Trailing Silence Pumped", "0 ms (`activityEnd`)", f"{tb['silence_ms_sent']} ms ({tb['silence_chunks_sent']} chunks)")
    _row("Post-Speech -> `toolCall`", f"**{ta['post_speech_to_tool_ms']:.1f} ms**", f"**{tb['post_speech_to_tool_ms']:.1f} ms**")
    _row("Predicted Args", f"`({ta['snap']['norm_x']}, {ta['snap']['norm_y']})` `{ta['snap']['target_label_pred']}`", f"`({tb['snap']['norm_x']}, {tb['snap']['norm_y']})` `{tb['snap']['target_label_pred']}`")
    _row("Raw Pixel & Error", f"`({ta['snap']['raw_px']}, {ta['snap']['raw_py']})` / **{ta['snap']['raw_err_px']:.2f} px** (InBox: {ta['snap']['raw_in_box']})", f"`({tb['snap']['raw_px']}, {tb['snap']['raw_py']})` / **{tb['snap']['raw_err_px']:.2f} px** (InBox: {tb['snap']['raw_in_box']})")
    _row("Snapped Pixel & Error", f"`({ta['snap']['snapped_px']}, {ta['snap']['snapped_py']})` / **{ta['snap']['snapped_err_px']:.2f} px** (InBox: {ta['snap']['snapped_in_box']})", f"`({tb['snap']['snapped_px']}, {tb['snap']['snapped_py']})` / **{tb['snap']['snapped_err_px']:.2f} px** (InBox: {tb['snap']['snapped_in_box']})")

    ca = ta["click"]["gui_click"]
    cb = tb["click"]["gui_click"]
    _row("Win32 `SendInput` + GUI Confirm", f"{ca['clicked_label']} at ({ca['x_root']}, {ca['y_root']}) in **{ta['click']['gui_confirm_ms']:.2f} ms**" if ca else "No GUI click", f"{cb['clicked_label']} at ({cb['x_root']}, {cb['y_root']}) in **{tb['click']['gui_confirm_ms']:.2f} ms**" if cb else "No GUI click")
    _row("Post-`toolResponse` -> `turnComplete`", f"{ta['post_tool_turn_ms']:.1f} ms" if ta["post_tool_turn_ms"] is not None else "timeout", f"{tb['post_tool_turn_ms']:.1f} ms" if tb["post_tool_turn_ms"] is not None else "timeout")
    _row("Audio Emitted (Pre / Post Tool)", f"{ta['pre_tool_audio_bytes']:,} B / {ta['post_tool_audio_bytes']:,} B", f"{tb['pre_tool_audio_bytes']:,} B / {tb['post_tool_audio_bytes']:,} B")
    _row("Usage (Pre-Tool)", _tok_str(ua_pre), _tok_str(ub_pre))
    _row("Usage (Post-Tool)", _tok_str(ua_post), _tok_str(ub_post))

    lines.extend([
        "",
        "## 3. Observations",
        "",
        f"- **Server VAD Silence Penalty:** Trial B waited `{tb['post_speech_to_tool_ms'] - ta['post_speech_to_tool_ms']:+.1f} ms` relative to Trial A after the last spoken sample (`{tb['silence_ms_sent']} ms` of trailing silence sent before `toolCall`).",
        f"- **End-to-End Local Perception + Actuation Overhead:** `{cap_metrics['capture_ms'] + cap_metrics['encode_ms'] + (ta['click']['gui_confirm_ms'] or 0):.2f} ms` total (`capture {cap_metrics['capture_ms']:.2f} ms` + `resize/PNG {cap_metrics['encode_ms']:.2f} ms` + `SendInput/GUI {ta['click']['gui_confirm_ms'] or 0:.2f} ms`).",
    ])
    return "\n".join(lines) + "\n"


async def async_main(dry_run: bool) -> None:
    _configure_win32()
    dpi_ok = user32.SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    sw = user32.GetSystemMetrics(SM_CXSCREEN)
    sh = user32.GetSystemMetrics(SM_CYSCREEN)

    audio_meta = load_spoken_wav(WAV_PATH)
    dialog = DesktopTestDialog(sw, sh)
    try:
        png_bytes, cap_metrics = capture_and_encode_png(sw, sh)
        CAPTURED_PNG_PATH.write_bytes(png_bytes)
        target = dialog.get_control("Export CSV")

        summary = {
            "dpi_ok": bool(dpi_ok),
            "screen": [sw, sh],
            "audio": {k: v for k, v in audio_meta.items() if k != "chunks"},
            "chunk_count": len(audio_meta["chunks"]),
            "capture": cap_metrics,
            "target_box": {
                "label": target.label,
                "x": target.x,
                "y": target.y,
                "w": target.w,
                "h": target.h,
                "cx": target.cx,
                "cy": target.cy,
            },
            "controls": [
                {"label": c.label, "x": c.x, "y": c.y, "w": c.w, "h": c.h, "cx": c.cx, "cy": c.cy}
                for c in dialog.controls
            ],
        }

        if dry_run:
            print(json.dumps({"dry_run": True, **summary}, indent=2))
            return

        api_key = KEY_PATH.read_text(encoding="utf-8").strip()
        png_b64 = base64.b64encode(png_bytes).decode("ascii")

        trial_a = await run_live_trial(
            mode_name="Trial A (Client-Driven VAD)",
            client_vad=True,
            api_key=api_key,
            png_b64=png_b64,
            audio_chunks=audio_meta["chunks"],
            dialog=dialog,
            sw=sw,
            sh=sh,
        )

        # Brief settle between trials
        await _sleep_until_with_pump(time.perf_counter() + 0.250, dialog)

        trial_b = await run_live_trial(
            mode_name="Trial B (Server Automatic VAD)",
            client_vad=False,
            api_key=api_key,
            png_b64=png_b64,
            audio_chunks=audio_meta["chunks"],
            dialog=dialog,
            sw=sw,
            sh=sh,
        )

        trials = [trial_a, trial_b]
        md = format_results_markdown(
            sw=sw,
            sh=sh,
            audio_meta=audio_meta,
            cap_metrics=cap_metrics,
            target=target,
            controls=dialog.controls,
            trials=trials,
        )
        RESULTS_MD_PATH.write_text(md, encoding="utf-8")

        print(json.dumps({"summary": summary, "trials": trials}, indent=2, default=str))
    finally:
        dialog.close()


def run_dry_run_sync() -> None:
    _configure_win32()
    dpi_ok = user32.SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    sw = user32.GetSystemMetrics(SM_CXSCREEN)
    sh = user32.GetSystemMetrics(SM_CYSCREEN)
    audio_meta = load_spoken_wav(WAV_PATH)
    dialog = DesktopTestDialog(sw, sh)
    try:
        png_bytes, cap_metrics = capture_and_encode_png(sw, sh)
        CAPTURED_PNG_PATH.write_bytes(png_bytes)
        target = dialog.get_control("Export CSV")
        print(
            json.dumps(
                {
                    "dry_run": True,
                    "dpi_ok": bool(dpi_ok),
                    "screen": [sw, sh],
                    "audio": {k: v for k, v in audio_meta.items() if k != "chunks"},
                    "chunk_count": len(audio_meta["chunks"]),
                    "capture": cap_metrics,
                    "target_box": {
                        "label": target.label,
                        "x": target.x,
                        "y": target.y,
                        "w": target.w,
                        "h": target.h,
                        "cx": target.cx,
                        "cy": target.cy,
                    },
                },
                indent=2,
            ),
            flush=True,
        )
    finally:
        dialog.close()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true", help="Verify local UI, WAV, capture, and PNG only.")
    args = parser.parse_args()
    if args.dry_run:
        run_dry_run_sync()
        return
    asyncio.run(async_main(dry_run=False))


if __name__ == "__main__":
    main()
