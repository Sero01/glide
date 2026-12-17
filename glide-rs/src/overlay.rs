//! Glide Direct2D + DirectWrite two-layer harness HUD overlay:
//! 1. Full-screen click-through canvas (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`)
//!    rendering the custom animated agent cursor + click ripple, target highlight boxes, full wrapped
//!    response drawer, and 2-second cancelable risk countdown card.
//! 2. Compact non-focus-stealing interactive top harness bar (`WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//!    with `WM_MOUSEACTIVATE => MA_NOACTIVATE`) rendering the animated dots avatar, phase status, and
//!    clickable Mute, Stop/Cancel, and Close controls.
//!
//! Both windows are composited via `ID2D1DCRenderTarget` + premultiplied 32-bpp DIB + `UpdateLayeredWindow(ULW_ALPHA)`
//! and verified excluded from DXGI capture via `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`.

use crate::core::RectPx;
use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::f32::consts::TAU;
use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use windows::core::w;
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_LINE_JOIN_ROUND,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
    HBRUSH, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowDisplayAffinity, GetWindowLongPtrW, KillTimer, LoadCursorW, PeekMessageW,
    PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW, SetCursor,
    SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    UpdateLayeredWindow, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HCURSOR, HICON, HTCLIENT,
    HTTRANSPARENT, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG, PM_REMOVE, SW_SHOWNOACTIVATE,
    ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
    WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_QUIT, WM_SETCURSOR,
    WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_HUD_UPDATE: u32 = WM_APP + 1;
const WM_MOUSELEAVE_CODE: u32 = 0x02A3;
const ANIM_TIMER_ID: usize = 1;
const ANIM_TICK_MS: u32 = 30;

const BAR_MAX_WIDTH: i32 = 436;
const BAR_HEIGHT: i32 = 48;
const BAR_TOP_OFFSET: i32 = 14;
const BAR_BTN_SIZE: f32 = 28.0;
const BAR_BTN_GAP: f32 = 6.0;
const BAR_RIGHT_PAD: f32 = 12.0;

const CURSOR_GLIDE_SECS: f32 = 0.19;
const CURSOR_RIPPLE_SECS: f32 = 0.44;
const CURSOR_IDLE_HOLD_SECS: f32 = 2.6;
const CURSOR_IDLE_FADE_SECS: f32 = 0.7;

static REGISTER_HUD_CLASSES: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudPhase {
    #[default]
    Idle,
    Listening,
    Thinking,
    Acting,
    RiskCountdown,
    PausedKillSwitch,
}

/// Interactive button commands emitted by the top harness bar without stealing foreground focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudCommand {
    ToggleMute,
    CancelExecution,
    CloseHarness,
}

/// Animated custom agent cursor state in virtual-desktop physical pixel coordinates.
#[derive(Debug, Clone)]
pub struct AgentCursorState {
    pub x: i32,
    pub y: i32,
    pub prev_x: i32,
    pub prev_y: i32,
    pub moved_at: Instant,
    pub clicked_at: Option<Instant>,
    pub label: Option<String>,
}

/// Visual state rendered by the Glide Direct2D harness HUD.
#[derive(Debug, Clone, Default)]
pub struct HudState {
    pub phase: HudPhase,
    pub status_text: String,
    /// Full untruncated conversational response text displayed in the auto-sizing response drawer.
    pub response_text: Option<String>,
    pub mic_muted: bool,
    /// Target bounding box in virtual-desktop physical pixel coordinates.
    pub highlight_box: Option<RectPx>,
    pub highlight_label: Option<String>,
    /// Smooth animated custom agent cursor + click ripple.
    pub agent_cursor: Option<AgentCursorState>,
    /// Remaining countdown seconds (`2.0 -> 0.0`) when the Local Risk Gate is confirming.
    pub risk_countdown_secs: Option<f32>,
    pub risk_reason: Option<String>,
    /// Total risk countdown duration in seconds (default `2.0`) for progress-bar ratio.
    pub risk_total_secs: f32,
}

/// Wait-free handle used by the runtime harness, executor, and risk gate to push HUD updates.
#[derive(Clone)]
pub struct HudHandle {
    state: Arc<ArcSwap<HudState>>,
    canvas_hwnd_raw: isize,
    bar_hwnd_raw: isize,
    capture_excluded: bool,
}

impl fmt::Debug for HudHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HudHandle")
            .field("canvas_hwnd_raw", &format_args!("0x{:X}", self.canvas_hwnd_raw))
            .field("bar_hwnd_raw", &format_args!("0x{:X}", self.bar_hwnd_raw))
            .field("capture_excluded", &self.capture_excluded)
            .finish()
    }
}

#[allow(dead_code)]
impl HudHandle {
    pub fn is_capture_excluded(&self) -> bool {
        self.capture_excluded
    }

    pub fn hwnd_raw(&self) -> isize {
        self.canvas_hwnd_raw
    }

    pub fn bar_hwnd_raw(&self) -> isize {
        self.bar_hwnd_raw
    }

    pub fn current_state(&self) -> Arc<HudState> {
        self.state.load_full()
    }

    fn notify_update(&self) {
        if self.canvas_hwnd_raw != 0 {
            let hwnd = HWND(self.canvas_hwnd_raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(hwnd, WM_HUD_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// Atomically publish a new [`HudState`] and wake the `"glide-hud"` thread (`< 5 µs`, non-blocking).
    pub fn update(&self, next: HudState) {
        self.state.store(Arc::new(next));
        self.notify_update();
    }

    fn mutate<F: FnOnce(&mut HudState)>(&self, f: F) {
        let prev = self.state.load_full();
        let mut next = (*prev).clone();
        f(&mut next);
        self.update(next);
    }

    pub fn set_status(&self, phase: HudPhase, text: impl Into<String>) {
        let text = text.into();
        self.mutate(|st| {
            st.phase = phase;
            st.status_text = text;
            st.highlight_box = None;
            st.highlight_label = None;
            st.risk_countdown_secs = None;
            st.risk_reason = None;
            st.risk_total_secs = 2.0;
        });
    }

    pub fn set_target(
        &self,
        text: impl Into<String>,
        box_px: Option<RectPx>,
        label: Option<&str>,
    ) {
        let text = text.into();
        let lbl = label.map(str::to_string);
        self.mutate(|st| {
            st.phase = HudPhase::Acting;
            st.status_text = text;
            st.highlight_box = box_px;
            st.highlight_label = lbl;
            st.risk_countdown_secs = None;
            st.risk_reason = None;
            st.risk_total_secs = 2.0;
        });
    }

    pub fn set_response(&self, text: impl Into<String>) {
        let raw = text.into();
        let trimmed = raw.trim().to_string();
        self.mutate(|st| {
            st.response_text = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        });
    }

    pub fn clear_response(&self) {
        self.mutate(|st| {
            st.response_text = None;
        });
    }

    pub fn set_muted(&self, muted: bool) {
        self.mutate(|st| {
            st.mic_muted = muted;
        });
    }

    pub fn set_agent_cursor(
        &self,
        x: i32,
        y: i32,
        is_click: bool,
        label: Option<&str>,
    ) {
        let now = Instant::now();
        let lbl = label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        self.mutate(|st| {
            let (prev_x, prev_y) = st
                .agent_cursor
                .as_ref()
                .map(|c| {
                    let (cx, cy) = interpolate_cursor_pos(c, now);
                    (cx.round() as i32, cy.round() as i32)
                })
                .unwrap_or((x, y));
            st.agent_cursor = Some(AgentCursorState {
                x,
                y,
                prev_x,
                prev_y,
                moved_at: now,
                clicked_at: if is_click { Some(now) } else { None },
                label: lbl,
            });
        });
    }

    pub fn clear_agent_cursor(&self) {
        self.mutate(|st| {
            st.agent_cursor = None;
        });
    }

    pub fn set_risk_countdown(
        &self,
        reason: impl Into<String>,
        remaining_s: f32,
        total_s: f32,
        box_px: Option<RectPx>,
    ) {
        self.set_risk_countdown_with_label(reason, remaining_s, total_s, box_px, None);
    }

    pub fn set_risk_countdown_with_label(
        &self,
        reason: impl Into<String>,
        remaining_s: f32,
        total_s: f32,
        box_px: Option<RectPx>,
        target_label: Option<&str>,
    ) {
        let total = if total_s > 0.01 { total_s } else { 2.0 };
        let rem = remaining_s.clamp(0.0, total);
        let reason_str = reason.into();
        let lbl = target_label.map(str::to_string);
        self.mutate(|st| {
            st.phase = HudPhase::RiskCountdown;
            st.status_text = format!(
                "Confirm: {} ({rem:.1}s)",
                lbl.as_deref().unwrap_or("High-impact action")
            );
            st.highlight_box = box_px;
            st.highlight_label = lbl;
            st.risk_countdown_secs = Some(rem);
            st.risk_reason = Some(reason_str);
            st.risk_total_secs = total;
        });
    }
}

/// Owns the dedicated `"glide-hud"` Win32 + Direct2D thread and destroys both windows cleanly on drop.
pub struct HudOverlayGuard {
    handle: HudHandle,
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl HudOverlayGuard {
    /// Launch the Glide HUD overlay without a command consumer (for previews/doctor/tests).
    pub fn start(monitor_bounds: RectPx) -> Result<Self> {
        Self::start_inner(monitor_bounds, None, None)
    }

    /// Launch the Glide HUD overlay and forward interactive top-bar clicks (`Mute`, `Stop`, `Close`)
    /// to `cmd_tx` without ever stealing foreground window focus. Also sets `cancel_flag`
    /// immediately on the HUD thread when Stop is clicked so active risk countdowns abort in `<40 ms`.
    pub fn start_with_commands(
        monitor_bounds: RectPx,
        cmd_tx: UnboundedSender<HudCommand>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        Self::start_inner(monitor_bounds, Some(cmd_tx), cancel_flag)
    }

    fn start_inner(
        monitor_bounds: RectPx,
        cmd_tx: Option<UnboundedSender<HudCommand>>,
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        let width = monitor_bounds.width();
        let height = monitor_bounds.height();
        if width <= 0 || height <= 0 {
            anyhow::bail!(
                "Invalid monitor bounds for Direct2D HUD: {}x{}",
                width,
                height
            );
        }

        let state = Arc::new(ArcSwap::from_pointee(HudState {
            phase: HudPhase::Idle,
            status_text: "Ready".to_string(),
            risk_total_secs: 2.0,
            ..HudState::default()
        }));
        let state_thread = Arc::clone(&state);

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(isize, isize, u32, bool)>>(1);

        let join_handle = thread::Builder::new()
            .name("glide-hud".to_string())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };
                let bar_w = BAR_MAX_WIDTH.min((width - 24).max(240));
                let bar_h = BAR_HEIGHT;
                let bar_left = monitor_bounds.left + (width - bar_w) / 2;
                let bar_top = monitor_bounds.top + BAR_TOP_OFFSET;
                let bar_bounds = RectPx {
                    left: bar_left,
                    top: bar_top,
                    right: bar_left + bar_w,
                    bottom: bar_top + bar_h,
                };

                let mut bar_ctx = Box::new(BarWndContext {
                    bar_w: bar_w as f32,
                    bar_h: bar_h as f32,
                    hovered: None,
                    tracking_leave: false,
                    dirty: false,
                    cmd_tx,
                    cancel_flag,
                });
                let bar_ctx_ptr: *mut BarWndContext = &mut *bar_ctx;

                let init_res = (|| -> Result<(HWND, HWND, HudRenderer, bool)> {
                    let hmod = unsafe { GetModuleHandleW(None) }
                        .context("GetModuleHandleW for HUD window")?;
                    let hinstance = HINSTANCE::from(hmod);

                    register_hud_window_classes(hinstance)?;

                    let canvas_ex = WS_EX_NOACTIVATE
                        | WS_EX_TRANSPARENT
                        | WS_EX_LAYERED
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW;

                    let canvas_hwnd = unsafe {
                        CreateWindowExW(
                            canvas_ex,
                            w!("GlideHudCanvasWindow"),
                            w!("Glide Canvas HUD"),
                            WS_POPUP,
                            monitor_bounds.left,
                            monitor_bounds.top,
                            width,
                            height,
                            None,
                            None,
                            hinstance,
                            None,
                        )
                    }
                    .context("CreateWindowExW for Glide Canvas HUD")?;

                    if let Err(err) = verify_exclude_from_capture(canvas_hwnd) {
                        let _ = unsafe { DestroyWindow(canvas_hwnd) };
                        return Err(err);
                    }

                    let bar_ex = WS_EX_NOACTIVATE
                        | WS_EX_LAYERED
                        | WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW;

                    let bar_hwnd = match unsafe {
                        CreateWindowExW(
                            bar_ex,
                            w!("GlideHudBarWindow"),
                            w!("Glide Bar HUD"),
                            WS_POPUP,
                            bar_bounds.left,
                            bar_bounds.top,
                            bar_w,
                            bar_h,
                            None,
                            None,
                            hinstance,
                            None,
                        )
                    } {
                        Ok(h) => h,
                        Err(err) => {
                            let _ = unsafe { DestroyWindow(canvas_hwnd) };
                            return Err(err).context("CreateWindowExW for Glide Bar HUD");
                        }
                    };

                    if let Err(err) = verify_exclude_from_capture(bar_hwnd) {
                        let _ = unsafe { DestroyWindow(bar_hwnd) };
                        let _ = unsafe { DestroyWindow(canvas_hwnd) };
                        return Err(err);
                    }

                    unsafe {
                        SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, bar_ctx_ptr as isize);
                    }

                    let renderer = match HudRenderer::new(
                        canvas_hwnd,
                        monitor_bounds,
                        bar_hwnd,
                        bar_bounds,
                    ) {
                        Ok(r) => r,
                        Err(err) => {
                            unsafe {
                                SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, 0);
                                let _ = DestroyWindow(bar_hwnd);
                                let _ = DestroyWindow(canvas_hwnd);
                            }
                            return Err(err);
                        }
                    };

                    unsafe {
                        let _ = ShowWindow(canvas_hwnd, SW_SHOWNOACTIVATE);
                        let _ = ShowWindow(bar_hwnd, SW_SHOWNOACTIVATE);
                        let _ = SetTimer(bar_hwnd, ANIM_TIMER_ID, ANIM_TICK_MS, None);
                    }

                    let now = Instant::now();
                    let initial_snapshot = state_thread.load();
                    if let Err(err) = renderer.render_canvas(&initial_snapshot, now) {
                        unsafe {
                            let _ = KillTimer(bar_hwnd, ANIM_TIMER_ID);
                            SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, 0);
                            let _ = DestroyWindow(bar_hwnd);
                            let _ = DestroyWindow(canvas_hwnd);
                        }
                        return Err(err).context("initial Direct2D canvas render");
                    }
                    if let Err(err) = renderer.render_bar(&initial_snapshot, 0.0, None) {
                        unsafe {
                            let _ = KillTimer(bar_hwnd, ANIM_TIMER_ID);
                            SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, 0);
                            let _ = DestroyWindow(bar_hwnd);
                            let _ = DestroyWindow(canvas_hwnd);
                        }
                        return Err(err).context("initial Direct2D bar render");
                    }

                    Ok((canvas_hwnd, bar_hwnd, renderer, true))
                })();

                let (canvas_hwnd, bar_hwnd, renderer, capture_excluded) = match init_res {
                    Ok(v) => {
                        let c_raw = v.0 .0 as isize;
                        let b_raw = v.1 .0 as isize;
                        let _ = tx.send(Ok((c_raw, b_raw, tid, v.3)));
                        v
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        return;
                    }
                };

                info!(
                    tid,
                    canvas_hwnd = format_args!("0x{:X}", canvas_hwnd.0 as isize),
                    bar_hwnd = format_args!("0x{:X}", bar_hwnd.0 as isize),
                    width,
                    height,
                    capture_excluded,
                    "Direct2D Glide two-layer harness HUD active"
                );

                let anim_origin = Instant::now();
                let mut canvas_was_animating = false;
                let mut msg = MSG::default();
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        if msg.message == WM_HUD_UPDATE {
                            let mut extra = MSG::default();
                            while PeekMessageW(
                                &mut extra,
                                canvas_hwnd,
                                WM_HUD_UPDATE,
                                WM_HUD_UPDATE,
                                PM_REMOVE,
                            )
                            .as_bool()
                            {}
                            let now = Instant::now();
                            let t = anim_origin.elapsed().as_secs_f32();
                            let snapshot = state_thread.load();
                            canvas_was_animating = cursor_needs_animation(&snapshot, now);
                            if let Err(err) = renderer.render_canvas(&snapshot, now) {
                                warn!(error = %err, "Direct2D canvas render failed");
                            }
                            if let Err(err) = renderer.render_bar(&snapshot, t, bar_ctx.hovered) {
                                warn!(error = %err, "Direct2D bar render failed");
                            }
                            continue;
                        }

                        if msg.message == WM_TIMER && msg.wParam.0 == ANIM_TIMER_ID {
                            let now = Instant::now();
                            let t = anim_origin.elapsed().as_secs_f32();
                            let snapshot = state_thread.load();
                            if let Err(err) = renderer.render_bar(&snapshot, t, bar_ctx.hovered) {
                                debug!(error = %err, "Direct2D bar animation render failed");
                            }
                            let needs_canvas = cursor_needs_animation(&snapshot, now);
                            if needs_canvas || canvas_was_animating {
                                canvas_was_animating = needs_canvas;
                                if let Err(err) = renderer.render_canvas(&snapshot, now) {
                                    debug!(error = %err, "Direct2D canvas animation render failed");
                                }
                            }
                            continue;
                        }

                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);

                        if bar_ctx.dirty {
                            bar_ctx.dirty = false;
                            let t = anim_origin.elapsed().as_secs_f32();
                            let snapshot = state_thread.load();
                            let _ = renderer.render_bar(&snapshot, t, bar_ctx.hovered);
                        }
                    }

                    let _ = KillTimer(bar_hwnd, ANIM_TIMER_ID);
                    SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(bar_hwnd);
                    let _ = DestroyWindow(canvas_hwnd);
                }

                drop(renderer);
                drop(bar_ctx);
                debug!(tid, "Direct2D Glide HUD thread exited cleanly");
            })
            .context("spawn glide-hud thread")?;

        let (canvas_hwnd_raw, bar_hwnd_raw, thread_id, capture_excluded) = match rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(err)) => {
                let _ = join_handle.join();
                return Err(err);
            }
            Err(_) => {
                let _ = join_handle.join();
                return Err(anyhow!(
                    "glide-hud thread terminated before reporting readiness"
                ));
            }
        };

        Ok(Self {
            handle: HudHandle {
                state,
                canvas_hwnd_raw,
                bar_hwnd_raw,
                capture_excluded,
            },
            thread_id,
            join_handle: Some(join_handle),
        })
    }

    pub fn handle(&self) -> HudHandle {
        self.handle.clone()
    }
}

impl Drop for HudOverlayGuard {
    fn drop(&mut self) {
        let hwnd = HWND(self.handle.canvas_hwnd_raw as *mut std::ffi::c_void);
        unsafe {
            if PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).is_err() {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

fn verify_exclude_from_capture(hwnd: HWND) -> Result<()> {
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
        .context("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed")?;
    let mut affinity = 0u32;
    let ok = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok()
        && affinity == WDA_EXCLUDEFROMCAPTURE.0;
    if !ok {
        anyhow::bail!("GetWindowDisplayAffinity did not report WDA_EXCLUDEFROMCAPTURE");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarButton {
    Mute,
    Stop,
    Close,
}

#[derive(Debug, Clone, Copy)]
struct BarButtonLayout {
    mute: D2D_RECT_F,
    stop: D2D_RECT_F,
    close: D2D_RECT_F,
}

fn bar_button_layout(bar_w: f32, bar_h: f32) -> BarButtonLayout {
    let top = (bar_h - BAR_BTN_SIZE) * 0.5;
    let bottom = top + BAR_BTN_SIZE;

    let close_r = bar_w - BAR_RIGHT_PAD;
    let close_l = close_r - BAR_BTN_SIZE;

    let stop_r = close_l - BAR_BTN_GAP;
    let stop_l = stop_r - BAR_BTN_SIZE;

    let mute_r = stop_l - BAR_BTN_GAP;
    let mute_l = mute_r - BAR_BTN_SIZE;

    BarButtonLayout {
        mute: D2D_RECT_F {
            left: mute_l,
            top,
            right: mute_r,
            bottom,
        },
        stop: D2D_RECT_F {
            left: stop_l,
            top,
            right: stop_r,
            bottom,
        },
        close: D2D_RECT_F {
            left: close_l,
            top,
            right: close_r,
            bottom,
        },
    }
}

pub fn hit_test_bar_button(x: f32, y: f32, bar_w: f32, bar_h: f32) -> Option<BarButton> {
    let layout = bar_button_layout(bar_w, bar_h);
    if rect_contains_pt(layout.mute, x, y) {
        Some(BarButton::Mute)
    } else if rect_contains_pt(layout.stop, x, y) {
        Some(BarButton::Stop)
    } else if rect_contains_pt(layout.close, x, y) {
        Some(BarButton::Close)
    } else {
        None
    }
}

#[inline]
fn rect_contains_pt(r: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

struct BarWndContext {
    bar_w: f32,
    bar_h: f32,
    hovered: Option<BarButton>,
    tracking_leave: bool,
    dirty: bool,
    cmd_tx: Option<UnboundedSender<HudCommand>>,
    cancel_flag: Option<Arc<AtomicBool>>,
}

fn register_hud_window_classes(hinstance: HINSTANCE) -> Result<()> {
    let mut reg_err: Option<anyhow::Error> = None;
    REGISTER_HUD_CLASSES.call_once(|| {
        let canvas_wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(canvas_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: w!("GlideHudCanvasWindow"),
            hIconSm: HICON::default(),
        };
        if unsafe { RegisterClassExW(&canvas_wc) } == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                reg_err = Some(anyhow!(
                    "RegisterClassExW(GlideHudCanvasWindow) failed: {err:?}"
                ));
                return;
            }
        }

        let bar_wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(bar_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON::default(),
            hCursor: HCURSOR::default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: w!("GlideHudBarWindow"),
            hIconSm: HICON::default(),
        };
        if unsafe { RegisterClassExW(&bar_wc) } == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_CLASS_ALREADY_EXISTS {
                reg_err = Some(anyhow!(
                    "RegisterClassExW(GlideHudBarWindow) failed: {err:?}"
                ));
            }
        }
    });
    if let Some(err) = reg_err {
        return Err(err);
    }
    Ok(())
}

unsafe extern "system" fn canvas_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn bar_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_SETCURSOR => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarWndContext;
            let cursor_id = if !ptr.is_null() && (*ptr).hovered.is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            if let Ok(cur) = LoadCursorW(None, cursor_id) {
                SetCursor(cur);
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarWndContext;
            if !ptr.is_null() {
                let ctx = &mut *ptr;
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let next_hover = hit_test_bar_button(x, y, ctx.bar_w, ctx.bar_h);
                if next_hover != ctx.hovered {
                    ctx.hovered = next_hover;
                    ctx.dirty = true;
                }
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if TrackMouseEvent(&mut tme).is_ok() {
                        ctx.tracking_leave = true;
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_CODE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarWndContext;
            if !ptr.is_null() {
                let ctx = &mut *ptr;
                ctx.tracking_leave = false;
                if ctx.hovered.is_some() {
                    ctx.hovered = None;
                    ctx.dirty = true;
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut BarWndContext;
            if !ptr.is_null() {
                let ctx = &mut *ptr;
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                if let Some(btn) = hit_test_bar_button(x, y, ctx.bar_w, ctx.bar_h) {
                    if btn == BarButton::Stop {
                        if let Some(ref flag) = ctx.cancel_flag {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    if let Some(ref tx) = ctx.cmd_tx {
                        let cmd = match btn {
                            BarButton::Mute => HudCommand::ToggleMute,
                            BarButton::Stop => HudCommand::CancelExecution,
                            BarButton::Close => HudCommand::CloseHarness,
                        };
                        let _ = tx.send(cmd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct LayeredSurface {
    hwnd: HWND,
    bounds: RectPx,
    width: i32,
    height: i32,
    bind_rect: RECT,
    mem_dc: HDC,
    dib_bitmap: HBITMAP,
    prev_gdi_obj: HGDIOBJ,
}

impl LayeredSurface {
    fn new(hwnd: HWND, bounds: RectPx) -> Result<Self> {
        let width = bounds.width();
        let height = bounds.height();
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        if mem_dc.0.is_null() {
            anyhow::bail!("CreateCompatibleDC failed");
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down 32-bpp BGRA
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib_bitmap = match unsafe {
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        } {
            Ok(bmp) => bmp,
            Err(err) => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                }
                return Err(err).context("CreateDIBSection failed");
            }
        };
        let prev_gdi_obj = unsafe { SelectObject(mem_dc, dib_bitmap) };
        Ok(Self {
            hwnd,
            bounds,
            width,
            height,
            bind_rect: RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            },
            mem_dc,
            dib_bitmap,
            prev_gdi_obj,
        })
    }

    fn present(&self) -> Result<()> {
        let pt_dst = POINT {
            x: self.bounds.left,
            y: self.bounds.top,
        };
        let size = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&pt_dst),
                Some(&size),
                self.mem_dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .context("UpdateLayeredWindow(ULW_ALPHA)")
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.prev_gdi_obj);
            let _ = DeleteObject(self.dib_bitmap);
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

struct HudRenderer {
    canvas: LayeredSurface,
    bar: LayeredSurface,
    d2d_factory: ID2D1Factory,
    dc_target: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    round_stroke: ID2D1StrokeStyle,
    dwrite_factory: IDWriteFactory,
    status_format: IDWriteTextFormat,
    response_header_format: IDWriteTextFormat,
    response_body_format: IDWriteTextFormat,
    label_format: IDWriteTextFormat,
    risk_title_format: IDWriteTextFormat,
    risk_reason_format: IDWriteTextFormat,
}

impl HudRenderer {
    fn new(
        canvas_hwnd: HWND,
        monitor_bounds: RectPx,
        bar_hwnd: HWND,
        bar_bounds: RectPx,
    ) -> Result<Self> {
        let canvas = LayeredSurface::new(canvas_hwnd, monitor_bounds)?;
        let bar = LayeredSurface::new(bar_hwnd, bar_bounds)?;

        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .context("D2D1CreateFactory")?;

        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            // Keep 96 DPI (1 DIP == 1 physical pixel) so virtual-desktop physical RectPx
            // coordinates map 1:1 on Per-Monitor DPI v2 monitors.
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };

        let dc_target = unsafe { d2d_factory.CreateDCRenderTarget(&rt_props) }
            .context("CreateDCRenderTarget")?;
        unsafe {
            dc_target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            dc_target
                .BindDC(canvas.mem_dc, &canvas.bind_rect)
                .context("BindDC")?;
        }

        let brush = unsafe {
            dc_target.CreateSolidColorBrush(&rgba(255, 255, 255, 1.0), None)
        }
        .context("CreateSolidColorBrush")?;

        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 4.0,
            ..Default::default()
        };
        let round_stroke = unsafe { d2d_factory.CreateStrokeStyle(&stroke_props, None) }
            .context("CreateStrokeStyle")?;

        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
                .context("DWriteCreateFactory")?;

        let status_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            13.0,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_WORD_WRAPPING_NO_WRAP,
        )?;

        let response_header_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_BOLD,
            10.5,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_WORD_WRAPPING_NO_WRAP,
        )?;

        let response_body_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_NORMAL,
            13.5,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            DWRITE_WORD_WRAPPING_WRAP,
        )?;

        let label_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            11.0,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_WORD_WRAPPING_NO_WRAP,
        )?;

        let risk_title_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_BOLD,
            13.0,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_WORD_WRAPPING_NO_WRAP,
        )?;

        let risk_reason_format = create_text_format(
            &dwrite_factory,
            DWRITE_FONT_WEIGHT_NORMAL,
            12.0,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            DWRITE_WORD_WRAPPING_WRAP,
        )?;

        Ok(Self {
            canvas,
            bar,
            d2d_factory,
            dc_target,
            brush,
            round_stroke,
            dwrite_factory,
            status_format,
            response_header_format,
            response_body_format,
            label_format,
            risk_title_format,
            risk_reason_format,
        })
    }

    fn render_bar(
        &self,
        state: &HudState,
        t: f32,
        hovered: Option<BarButton>,
    ) -> Result<()> {
        unsafe {
            self.dc_target.BindDC(self.bar.mem_dc, &self.bar.bind_rect)?;
            self.dc_target.BeginDraw();
            self.dc_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            let w = self.bar.width as f32;
            let h = self.bar.height as f32;

            let accent = if state.mic_muted && state.phase == HudPhase::Idle {
                rgba(248, 113, 113, 1.0)
            } else {
                phase_dot_color(state.phase)
            };

            // Subtle soft outer shadow halo.
            let shadow_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 2.0,
                    top: 3.0,
                    right: w - 2.0,
                    bottom: h - 1.0,
                },
                radiusX: 22.0,
                radiusY: 22.0,
            };
            self.brush.SetColor(&rgba(0, 0, 0, 0.28));
            self.dc_target.FillRoundedRectangle(&shadow_rr, &self.brush);

            // Main frosted-obsidian harness bar pill.
            let pill_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 3.0,
                    top: 3.0,
                    right: w - 3.0,
                    bottom: h - 3.0,
                },
                radiusX: 21.0,
                radiusY: 21.0,
            };
            self.brush.SetColor(&rgba(13, 17, 26, 0.93));
            self.dc_target.FillRoundedRectangle(&pill_rr, &self.brush);

            // Subtle phase-tinted border.
            let border_color = match state.phase {
                HudPhase::Idle if state.mic_muted => rgba(248, 113, 113, 0.45),
                HudPhase::Idle => rgba(148, 163, 184, 0.26),
                HudPhase::Listening => rgba(16, 185, 129, 0.58),
                HudPhase::Thinking => rgba(56, 189, 248, 0.55),
                HudPhase::Acting => rgba(99, 102, 241, 0.65),
                HudPhase::RiskCountdown => rgba(245, 158, 11, 0.85),
                HudPhase::PausedKillSwitch => rgba(239, 68, 68, 0.85),
            };
            self.brush.SetColor(&border_color);
            self.dc_target
                .DrawRoundedRectangle(&pill_rr, &self.brush, 1.25, None);

            // Left: Animated cute 4-dot avatar.
            self.draw_dots_avatar(30.0, h * 0.5, state.phase, state.mic_muted, t, accent);

            // Center: Clean single-line status text.
            let btns = bar_button_layout(w, h);
            let status_str = if state.mic_muted && state.phase == HudPhase::Idle {
                "Glide · Muted"
            } else if state.status_text.trim().is_empty() {
                default_phase_status(state.phase)
            } else {
                state.status_text.as_str()
            };
            let status_u16: Vec<u16> = status_str.encode_utf16().collect();
            let status_rect = D2D_RECT_F {
                left: 56.0,
                top: 4.0,
                right: (btns.mute.left - 8.0).max(64.0),
                bottom: h - 4.0,
            };
            self.brush.SetColor(&rgba(241, 245, 249, 0.96));
            self.dc_target.DrawText(
                &status_u16,
                &self.status_format,
                &status_rect,
                &self.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );

            // Right: Interactive Mute, Stop/Cancel, and Close icon buttons.
            self.draw_mute_button(btns.mute, state.mic_muted, hovered == Some(BarButton::Mute));
            let is_busy = matches!(
                state.phase,
                HudPhase::Thinking | HudPhase::Acting | HudPhase::RiskCountdown
            );
            self.draw_stop_button(btns.stop, is_busy, hovered == Some(BarButton::Stop));
            self.draw_close_button(btns.close, hovered == Some(BarButton::Close));

            self.dc_target
                .EndDraw(None, None)
                .context("Direct2D EndDraw bar")?;
        }
        self.bar.present()
    }

    unsafe fn draw_dots_avatar(
        &self,
        cx: f32,
        cy: f32,
        phase: HudPhase,
        muted: bool,
        t: f32,
        accent: D2D1_COLOR_F,
    ) {
        // Soft ambient glow behind active dots.
        if !muted && phase != HudPhase::Idle {
            let glow_alpha = 0.14 + 0.06 * (t * 4.0).sin().abs();
            self.brush.SetColor(&D2D1_COLOR_F {
                a: glow_alpha,
                ..accent
            });
            self.dc_target.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: cx, y: cy },
                    radiusX: 14.5,
                    radiusY: 14.5,
                },
                &self.brush,
            );
        }

        let palette: [D2D1_COLOR_F; 4] = if muted && phase == HudPhase::Idle {
            [
                rgba(100, 116, 139, 0.72),
                rgba(100, 116, 139, 0.62),
                rgba(100, 116, 139, 0.72),
                rgba(100, 116, 139, 0.62),
            ]
        } else {
            match phase {
                HudPhase::Idle => [
                    rgba(148, 197, 255, 0.92),
                    rgba(186, 230, 253, 0.95),
                    rgba(165, 180, 252, 0.92),
                    rgba(196, 181, 253, 0.88),
                ],
                HudPhase::Listening => [
                    rgba(52, 211, 153, 0.98),
                    rgba(16, 185, 129, 0.98),
                    rgba(45, 212, 191, 0.98),
                    rgba(110, 231, 183, 0.98),
                ],
                HudPhase::Thinking => [
                    rgba(56, 189, 248, 0.98),
                    rgba(129, 140, 248, 0.98),
                    rgba(34, 211, 238, 0.98),
                    rgba(167, 139, 250, 0.98),
                ],
                HudPhase::Acting => [
                    rgba(56, 189, 248, 1.0),
                    rgba(99, 102, 241, 1.0),
                    rgba(192, 132, 252, 1.0),
                    rgba(125, 211, 252, 1.0),
                ],
                HudPhase::RiskCountdown => [
                    rgba(251, 191, 36, 1.0),
                    rgba(245, 158, 11, 1.0),
                    rgba(253, 224, 71, 0.96),
                    rgba(251, 146, 60, 1.0),
                ],
                HudPhase::PausedKillSwitch => [
                    rgba(248, 113, 113, 0.95),
                    rgba(239, 68, 68, 0.95),
                    rgba(252, 165, 165, 0.95),
                    rgba(248, 113, 113, 0.95),
                ],
            }
        };

        for (i, color) in palette.iter().enumerate() {
            let fi = i as f32;
            let (dx, dy, r) = if muted && phase == HudPhase::Idle {
                let col = (i % 2) as f32 - 0.5;
                let row = (i / 2) as f32 - 0.5;
                (col * 7.5, row * 7.5, 2.3)
            } else {
                match phase {
                    HudPhase::Idle => {
                        // Gentle floating breathing wave across 4 cute dots.
                        let x_off = (fi - 1.5) * 6.4;
                        let phase_off = fi * 0.85;
                        let y_off = (t * 1.9 + phase_off).sin() * 2.4;
                        let rad = 2.6 + 0.35 * (t * 1.9 + phase_off).cos();
                        (x_off, y_off, rad)
                    }
                    HudPhase::Listening => {
                        // Playful voice-wave bounce.
                        let x_off = (fi - 1.5) * 6.6;
                        let phase_off = fi * 1.15;
                        let y_off = (t * 7.2 + phase_off).sin() * 5.2;
                        let rad = 2.6 + 0.85 * (t * 7.2 + phase_off).sin().abs();
                        (x_off, y_off, rad)
                    }
                    HudPhase::Thinking => {
                        // Smooth constellation orbit.
                        let angle = t * 3.4 + fi * (TAU / 4.0);
                        let x_off = angle.cos() * 8.4;
                        let y_off = angle.sin() * 5.6;
                        let rad = 2.5 + 0.95 * (0.5 + 0.5 * (angle + 0.6).sin());
                        (x_off, y_off, rad)
                    }
                    HudPhase::Acting => {
                        // Brisk figure-8 / lemniscate dance while actively executing.
                        let angle = t * 4.8 + fi * (TAU / 4.0);
                        let x_off = angle.cos() * 9.5;
                        let y_off = (angle * 2.0).sin() * 5.2;
                        let rad = 2.6 + 0.95 * (0.5 + 0.5 * angle.cos());
                        (x_off, y_off, rad)
                    }
                    HudPhase::RiskCountdown => {
                        let angle = t * 2.4 + fi * (TAU / 4.0);
                        let pulse = 0.75 + 0.25 * (t * 6.0).sin().abs();
                        (angle.cos() * 6.5 * pulse, angle.sin() * 6.5 * pulse, 2.9 * pulse + 0.6)
                    }
                    HudPhase::PausedKillSwitch => {
                        let x_off = (fi - 1.5) * 6.2;
                        (x_off, 0.0, 2.5)
                    }
                }
            };

            self.brush.SetColor(color);
            self.dc_target.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: cx + dx,
                        y: cy + dy,
                    },
                    radiusX: r,
                    radiusY: r,
                },
                &self.brush,
            );
        }
    }

    unsafe fn draw_mute_button(&self, rect: D2D_RECT_F, muted: bool, hovered: bool) {
        let rr = D2D1_ROUNDED_RECT {
            rect,
            radiusX: 14.0,
            radiusY: 14.0,
        };
        let bg = if muted {
            if hovered {
                rgba(239, 68, 68, 0.38)
            } else {
                rgba(239, 68, 68, 0.24)
            }
        } else if hovered {
            rgba(255, 255, 255, 0.16)
        } else {
            rgba(255, 255, 255, 0.07)
        };
        self.brush.SetColor(&bg);
        self.dc_target.FillRoundedRectangle(&rr, &self.brush);

        if muted {
            self.brush.SetColor(&rgba(248, 113, 113, 0.72));
            self.dc_target
                .DrawRoundedRectangle(&rr, &self.brush, 1.0, None);
        }

        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;
        let fg = if muted {
            rgba(254, 202, 202, 0.96)
        } else {
            rgba(226, 232, 240, 0.92)
        };
        self.brush.SetColor(&fg);

        // Mic capsule
        let cap = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: cx - 2.6,
                top: cy - 6.6,
                right: cx + 2.6,
                bottom: cy + 1.2,
            },
            radiusX: 2.6,
            radiusY: 2.6,
        };
        self.dc_target.FillRoundedRectangle(&cap, &self.brush);

        // Mic cradle + stem
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx - 5.0, y: cy - 1.2 },
            D2D_POINT_2F { x: cx - 4.2, y: cy + 2.4 },
            &self.brush,
            1.4,
            &self.round_stroke,
        );
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx - 4.2, y: cy + 2.4 },
            D2D_POINT_2F { x: cx + 4.2, y: cy + 2.4 },
            &self.brush,
            1.4,
            &self.round_stroke,
        );
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx + 4.2, y: cy + 2.4 },
            D2D_POINT_2F { x: cx + 5.0, y: cy - 1.2 },
            &self.brush,
            1.4,
            &self.round_stroke,
        );
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx, y: cy + 2.6 },
            D2D_POINT_2F { x: cx, y: cy + 6.2 },
            &self.brush,
            1.4,
            &self.round_stroke,
        );
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx - 2.8, y: cy + 6.2 },
            D2D_POINT_2F { x: cx + 2.8, y: cy + 6.2 },
            &self.brush,
            1.4,
            &self.round_stroke,
        );

        if muted {
            self.brush.SetColor(&rgba(248, 113, 113, 1.0));
            self.dc_target.DrawLine(
                D2D_POINT_2F { x: cx - 6.5, y: cy - 6.5 },
                D2D_POINT_2F { x: cx + 6.5, y: cy + 6.5 },
                &self.brush,
                1.8,
                &self.round_stroke,
            );
        }
    }

    unsafe fn draw_stop_button(&self, rect: D2D_RECT_F, is_busy: bool, hovered: bool) {
        let rr = D2D1_ROUNDED_RECT {
            rect,
            radiusX: 14.0,
            radiusY: 14.0,
        };
        let bg = if is_busy {
            if hovered {
                rgba(245, 158, 11, 0.36)
            } else {
                rgba(245, 158, 11, 0.22)
            }
        } else if hovered {
            rgba(255, 255, 255, 0.16)
        } else {
            rgba(255, 255, 255, 0.07)
        };
        self.brush.SetColor(&bg);
        self.dc_target.FillRoundedRectangle(&rr, &self.brush);

        if is_busy {
            self.brush.SetColor(&rgba(251, 191, 36, 0.75));
            self.dc_target
                .DrawRoundedRectangle(&rr, &self.brush, 1.0, None);
        }

        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;
        let fg = if is_busy {
            rgba(254, 240, 138, 0.98)
        } else {
            rgba(203, 213, 225, 0.88)
        };
        self.brush.SetColor(&fg);
        let sq = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: cx - 4.3,
                top: cy - 4.3,
                right: cx + 4.3,
                bottom: cy + 4.3,
            },
            radiusX: 2.0,
            radiusY: 2.0,
        };
        self.dc_target.FillRoundedRectangle(&sq, &self.brush);
    }

    unsafe fn draw_close_button(&self, rect: D2D_RECT_F, hovered: bool) {
        let rr = D2D1_ROUNDED_RECT {
            rect,
            radiusX: 14.0,
            radiusY: 14.0,
        };
        let bg = if hovered {
            rgba(239, 68, 68, 0.36)
        } else {
            rgba(255, 255, 255, 0.06)
        };
        self.brush.SetColor(&bg);
        self.dc_target.FillRoundedRectangle(&rr, &self.brush);

        let cx = (rect.left + rect.right) * 0.5;
        let cy = (rect.top + rect.bottom) * 0.5;
        let fg = if hovered {
            rgba(254, 226, 226, 0.98)
        } else {
            rgba(203, 213, 225, 0.86)
        };
        self.brush.SetColor(&fg);
        let d = 4.2f32;
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx - d, y: cy - d },
            D2D_POINT_2F { x: cx + d, y: cy + d },
            &self.brush,
            1.65,
            &self.round_stroke,
        );
        self.dc_target.DrawLine(
            D2D_POINT_2F { x: cx + d, y: cy - d },
            D2D_POINT_2F { x: cx - d, y: cy + d },
            &self.brush,
            1.65,
            &self.round_stroke,
        );
    }

    fn render_canvas(&self, state: &HudState, now: Instant) -> Result<()> {
        unsafe {
            self.dc_target
                .BindDC(self.canvas.mem_dc, &self.canvas.bind_rect)?;
            self.dc_target.BeginDraw();
            self.dc_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            let mon_w = self.canvas.width as f32;
            let mon_h = self.canvas.height as f32;

            // 1. Pre-click target highlight box (drawn beneath top cards and agent cursor).
            if let Some(target_rect) = state.highlight_box {
                if let Some((l, t, r, b)) =
                    desktop_rect_to_monitor_local(target_rect, self.canvas.bounds, 4)
                {
                    let is_risk = state.phase == HudPhase::RiskCountdown;
                    let (fill_color, stroke_color, stroke_w) = if is_risk {
                        (rgba(245, 158, 11, 0.14), rgba(245, 158, 11, 0.98), 2.4)
                    } else {
                        (rgba(56, 189, 248, 0.11), rgba(56, 189, 248, 0.95), 2.0)
                    };

                    let box_rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: l,
                            top: t,
                            right: r,
                            bottom: b,
                        },
                        radiusX: 8.0,
                        radiusY: 8.0,
                    };
                    self.brush.SetColor(&fill_color);
                    self.dc_target.FillRoundedRectangle(&box_rr, &self.brush);

                    self.brush.SetColor(&stroke_color);
                    self.dc_target
                        .DrawRoundedRectangle(&box_rr, &self.brush, stroke_w, None);

                    if let Some(label) = state
                        .highlight_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let u16_label: Vec<u16> = label.encode_utf16().collect();
                        let badge_w = measure_single_line_width(
                            &self.dwrite_factory,
                            &self.label_format,
                            &u16_label,
                            280.0,
                            22.0,
                        )
                        .clamp(56.0, 300.0);
                        let badge_h = 22.0f32;
                        let badge_left = l.clamp(4.0, (mon_w - badge_w - 4.0).max(4.0));
                        let badge_top = if t >= badge_h + 8.0 {
                            t - badge_h - 4.0
                        } else {
                            (b + 4.0).min((mon_h - badge_h - 4.0).max(4.0))
                        };
                        let badge_rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: badge_left,
                                top: badge_top,
                                right: badge_left + badge_w,
                                bottom: badge_top + badge_h,
                            },
                            radiusX: 6.0,
                            radiusY: 6.0,
                        };
                        self.brush.SetColor(&rgba(13, 17, 26, 0.92));
                        self.dc_target.FillRoundedRectangle(&badge_rr, &self.brush);
                        self.brush.SetColor(&stroke_color);
                        self.dc_target
                            .DrawRoundedRectangle(&badge_rr, &self.brush, 1.1, None);

                        self.brush.SetColor(&rgba(248, 250, 252, 0.98));
                        self.dc_target.DrawText(
                            &u16_label,
                            &self.label_format,
                            &badge_rr.rect,
                            &self.brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }

            let mut next_card_top = (BAR_TOP_OFFSET + BAR_HEIGHT + 10) as f32;

            // 2. Full auto-sizing conversational response drawer (zero truncation!).
            if let Some(resp) = state
                .response_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let card_w = 640.0f32.min((mon_w - 32.0).max(280.0));
                let inner_w = (card_w - 38.0).max(160.0);
                let max_body_h = (mon_h * 0.52).max(120.0);
                let resp_u16: Vec<u16> = resp.encode_utf16().collect();

                let body_h = match self.dwrite_factory.CreateTextLayout(
                    &resp_u16,
                    &self.response_body_format,
                    inner_w,
                    max_body_h,
                ) {
                    Ok(layout) => {
                        let mut metrics = DWRITE_TEXT_METRICS::default();
                        if layout.GetMetrics(&mut metrics).is_ok() {
                            metrics.height.clamp(22.0, max_body_h)
                        } else {
                            48.0
                        }
                    }
                    Err(_) => 48.0,
                };

                let card_h = (body_h + 40.0).min((mon_h - next_card_top - 24.0).max(68.0));
                let card_left = (mon_w - card_w) * 0.5;
                let card_top = next_card_top;

                let card_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: card_left,
                        top: card_top,
                        right: card_left + card_w,
                        bottom: card_top + card_h,
                    },
                    radiusX: 14.0,
                    radiusY: 14.0,
                };

                self.brush.SetColor(&rgba(13, 17, 26, 0.93));
                self.dc_target.FillRoundedRectangle(&card_rr, &self.brush);

                self.brush.SetColor(&rgba(148, 163, 184, 0.24));
                self.dc_target
                    .DrawRoundedRectangle(&card_rr, &self.brush, 1.15, None);

                // Subtle sky accent bar on the left edge.
                let accent_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: card_left + 10.0,
                        top: card_top + 12.0,
                        right: card_left + 13.0,
                        bottom: card_top + card_h - 12.0,
                    },
                    radiusX: 1.5,
                    radiusY: 1.5,
                };
                self.brush.SetColor(&rgba(56, 189, 248, 0.85));
                self.dc_target.FillRoundedRectangle(&accent_rr, &self.brush);

                // Micro header ("GLIDE").
                let hdr_u16: Vec<u16> = "GLIDE".encode_utf16().collect();
                let hdr_rect = D2D_RECT_F {
                    left: card_left + 22.0,
                    top: card_top + 8.0,
                    right: card_left + card_w - 16.0,
                    bottom: card_top + 23.0,
                };
                self.brush.SetColor(&rgba(125, 211, 252, 0.82));
                self.dc_target.DrawText(
                    &hdr_u16,
                    &self.response_header_format,
                    &hdr_rect,
                    &self.brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                // Full wrapped response body.
                let body_rect = D2D_RECT_F {
                    left: card_left + 22.0,
                    top: card_top + 26.0,
                    right: card_left + card_w - 16.0,
                    bottom: card_top + card_h - 10.0,
                };
                self.brush.SetColor(&rgba(241, 245, 249, 0.98));
                self.dc_target.DrawText(
                    &resp_u16,
                    &self.response_body_format,
                    &body_rect,
                    &self.brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                next_card_top = card_top + card_h + 10.0;
            }

            // 3. 2-Second Risk Gate Countdown Card.
            if let Some(rem) = state.risk_countdown_secs {
                let card_w = 520.0f32.min((mon_w - 24.0).max(260.0));
                let card_h = 74.0f32;
                let card_left = (mon_w - card_w) * 0.5;
                let card_top = next_card_top;
                let card_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: card_left,
                        top: card_top,
                        right: card_left + card_w,
                        bottom: card_top + card_h,
                    },
                    radiusX: 12.0,
                    radiusY: 12.0,
                };

                self.brush.SetColor(&rgba(69, 10, 10, 0.93));
                self.dc_target.FillRoundedRectangle(&card_rr, &self.brush);

                let amber = rgba(245, 158, 11, 0.98);
                self.brush.SetColor(&amber);
                self.dc_target
                    .DrawRoundedRectangle(&card_rr, &self.brush, 1.8, None);

                let headline = format!(
                    "CONFIRM HIGH-IMPACT ACTION ({:.1}s) — Click Stop or speak to cancel",
                    rem.max(0.0)
                );
                let headline_u16: Vec<u16> = headline.encode_utf16().collect();
                let headline_rect = D2D_RECT_F {
                    left: card_left + 16.0,
                    top: card_top + 7.0,
                    right: card_left + card_w - 16.0,
                    bottom: card_top + 29.0,
                };
                self.brush.SetColor(&rgba(255, 255, 255, 0.98));
                self.dc_target.DrawText(
                    &headline_u16,
                    &self.risk_title_format,
                    &headline_rect,
                    &self.brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                let reason = state
                    .risk_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("High-impact action requires local confirmation");
                let reason_u16: Vec<u16> = reason.encode_utf16().collect();
                let reason_rect = D2D_RECT_F {
                    left: card_left + 16.0,
                    top: card_top + 30.0,
                    right: card_left + card_w - 16.0,
                    bottom: card_top + 54.0,
                };
                self.brush.SetColor(&rgba(254, 243, 199, 0.92));
                self.dc_target.DrawText(
                    &reason_u16,
                    &self.risk_reason_format,
                    &reason_rect,
                    &self.brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );

                let bar_left = card_left + 16.0;
                let bar_right = card_left + card_w - 16.0;
                let bar_top = card_top + card_h - 13.0;
                let bar_bottom = card_top + card_h - 7.0;
                let track_rr = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: bar_left,
                        top: bar_top,
                        right: bar_right,
                        bottom: bar_bottom,
                    },
                    radiusX: 3.0,
                    radiusY: 3.0,
                };
                self.brush.SetColor(&rgba(255, 255, 255, 0.16));
                self.dc_target.FillRoundedRectangle(&track_rr, &self.brush);

                let ratio = risk_progress_ratio(rem, state.risk_total_secs);
                let fill_w = (bar_right - bar_left) * ratio;
                if fill_w >= 1.0 {
                    let fill_rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: bar_left,
                            top: bar_top,
                            right: bar_left + fill_w,
                            bottom: bar_bottom,
                        },
                        radiusX: 3.0,
                        radiusY: 3.0,
                    };
                    self.brush.SetColor(&amber);
                    self.dc_target.FillRoundedRectangle(&fill_rr, &self.brush);
                }
            }

            // 4. Custom animated agent cursor + click ripple (integrated-browser style).
            if let Some(ref cursor) = state.agent_cursor {
                let alpha = cursor_visibility_alpha(cursor, state.phase, now);
                if alpha > 0.01 {
                    let (gx, gy) = interpolate_cursor_pos(cursor, now);
                    let lx = gx - self.canvas.bounds.left as f32;
                    let ly = gy - self.canvas.bounds.top as f32;
                    if lx >= -32.0 && ly >= -32.0 && lx <= mon_w + 32.0 && ly <= mon_h + 32.0 {
                        self.draw_agent_cursor(lx, ly, cursor, alpha, now, mon_w, mon_h);
                    }
                }
            }

            self.dc_target
                .EndDraw(None, None)
                .context("Direct2D EndDraw canvas")?;
        }
        self.canvas.present()
    }

    unsafe fn draw_agent_cursor(
        &self,
        cx: f32,
        cy: f32,
        cursor: &AgentCursorState,
        alpha: f32,
        now: Instant,
        mon_w: f32,
        mon_h: f32,
    ) {
        // Expanding click ripple ring.
        if let Some(clicked_at) = cursor.clicked_at {
            let dt = now.saturating_duration_since(clicked_at).as_secs_f32();
            if dt <= CURSOR_RIPPLE_SECS {
                let p = (dt / CURSOR_RIPPLE_SECS).clamp(0.0, 1.0);
                let ease = 1.0 - (1.0 - p).powi(3);
                let rad = 5.0 + ease * 24.0;
                let ring_a = (1.0 - p) * 0.78 * alpha;
                self.brush.SetColor(&rgba(56, 189, 248, ring_a));
                self.dc_target.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: cx, y: cy },
                        radiusX: rad,
                        radiusY: rad,
                    },
                    &self.brush,
                    2.2 * (1.0 - 0.5 * p),
                    None,
                );
            }
        }

        // Sleek vector arrow pointer (tip at cx, cy) using Direct2D PathGeometry.
        let pts = [
            D2D_POINT_2F { x: cx, y: cy },
            D2D_POINT_2F { x: cx + 1.4, y: cy + 19.5 },
            D2D_POINT_2F { x: cx + 6.4, y: cy + 14.5 },
            D2D_POINT_2F { x: cx + 10.2, y: cy + 21.2 },
            D2D_POINT_2F { x: cx + 13.0, y: cy + 19.7 },
            D2D_POINT_2F { x: cx + 9.2, y: cy + 13.0 },
            D2D_POINT_2F { x: cx + 16.0, y: cy + 12.6 },
        ];

        // Drop shadow pass.
        if let Ok(shadow_geo) = build_polygon_geometry(&self.d2d_factory, &pts, 1.5, 2.2) {
            self.brush.SetColor(&rgba(0, 0, 0, 0.36 * alpha));
            self.dc_target.FillGeometry(&shadow_geo, &self.brush, None);
        }

        // Main pointer fill + crisp white border.
        if let Ok(geo) = build_polygon_geometry(&self.d2d_factory, &pts, 0.0, 0.0) {
            self.brush.SetColor(&rgba(59, 130, 246, 0.96 * alpha));
            self.dc_target.FillGeometry(&geo, &self.brush, None);

            self.brush.SetColor(&rgba(255, 255, 255, 0.98 * alpha));
            self.dc_target
                .DrawGeometry(&geo, &self.brush, 1.8, &self.round_stroke);
        }

        // Compact floating "Glide" badge next to the cursor tail.
        let tag = match cursor.label.as_deref() {
            Some(lbl) if !lbl.is_empty() => {
                let short: String = lbl.chars().take(18).collect();
                format!("Glide · {short}")
            }
            _ => "Glide".to_string(),
        };
        let tag_u16: Vec<u16> = tag.encode_utf16().collect();
        let tag_w = measure_single_line_width(
            &self.dwrite_factory,
            &self.label_format,
            &tag_u16,
            190.0,
            20.0,
        )
        .clamp(48.0, 200.0);
        let tag_h = 20.0f32;
        let tag_l = (cx + 15.0).clamp(4.0, (mon_w - tag_w - 4.0).max(4.0));
        let tag_t = (cy + 16.0).clamp(4.0, (mon_h - tag_h - 4.0).max(4.0));

        let tag_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: tag_l,
                top: tag_t,
                right: tag_l + tag_w,
                bottom: tag_t + tag_h,
            },
            radiusX: 10.0,
            radiusY: 10.0,
        };
        self.brush.SetColor(&rgba(30, 58, 138, 0.94 * alpha));
        self.dc_target.FillRoundedRectangle(&tag_rr, &self.brush);
        self.brush.SetColor(&rgba(125, 211, 252, 0.85 * alpha));
        self.dc_target
            .DrawRoundedRectangle(&tag_rr, &self.brush, 1.0, None);

        self.brush.SetColor(&rgba(248, 250, 252, 0.98 * alpha));
        self.dc_target.DrawText(
            &tag_u16,
            &self.label_format,
            &tag_rr.rect,
            &self.brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

unsafe fn build_polygon_geometry(
    factory: &ID2D1Factory,
    pts: &[D2D_POINT_2F],
    dx: f32,
    dy: f32,
) -> Result<windows::Win32::Graphics::Direct2D::ID2D1PathGeometry> {
    let geo = factory.CreatePathGeometry()?;
    let sink = geo.Open()?;
    if let Some(first) = pts.first() {
        sink.BeginFigure(
            D2D_POINT_2F {
                x: first.x + dx,
                y: first.y + dy,
            },
            D2D1_FIGURE_BEGIN_FILLED,
        );
        for p in pts.iter().skip(1) {
            sink.AddLine(D2D_POINT_2F {
                x: p.x + dx,
                y: p.y + dy,
            });
        }
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    }
    sink.Close()?;
    Ok(geo)
}

fn create_text_format(
    factory: &IDWriteFactory,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    size: f32,
    text_align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    para_align: windows::Win32::Graphics::DirectWrite::DWRITE_PARAGRAPH_ALIGNMENT,
    wrap: windows::Win32::Graphics::DirectWrite::DWRITE_WORD_WRAPPING,
) -> Result<IDWriteTextFormat> {
    let fmt = unsafe {
        factory.CreateTextFormat(
            w!("Segoe UI"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-US"),
        )
    }
    .context("CreateTextFormat")?;
    unsafe {
        fmt.SetTextAlignment(text_align)?;
        fmt.SetParagraphAlignment(para_align)?;
        fmt.SetWordWrapping(wrap)?;
    }
    Ok(fmt)
}

unsafe fn measure_single_line_width(
    factory: &IDWriteFactory,
    format: &IDWriteTextFormat,
    text_u16: &[u16],
    max_w: f32,
    max_h: f32,
) -> f32 {
    match factory.CreateTextLayout(text_u16, format, max_w, max_h) {
        Ok(layout) => {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut metrics).is_ok() {
                metrics.widthIncludingTrailingWhitespace + 16.0
            } else {
                96.0
            }
        }
        Err(_) => 96.0,
    }
}

/// Smooth cubic ease-out interpolation for the custom agent cursor.
pub fn interpolate_cursor_pos(cursor: &AgentCursorState, now: Instant) -> (f32, f32) {
    let dt = now.saturating_duration_since(cursor.moved_at).as_secs_f32();
    let t = (dt / CURSOR_GLIDE_SECS).clamp(0.0, 1.0);
    let ease = 1.0 - (1.0 - t).powi(3);
    let x = cursor.prev_x as f32 + (cursor.x - cursor.prev_x) as f32 * ease;
    let y = cursor.prev_y as f32 + (cursor.y - cursor.prev_y) as f32 * ease;
    (x, y)
}

fn cursor_visibility_alpha(cursor: &AgentCursorState, phase: HudPhase, now: Instant) -> f32 {
    if !matches!(phase, HudPhase::Idle) {
        return 1.0;
    }
    let dt = now.saturating_duration_since(cursor.moved_at).as_secs_f32();
    if dt <= CURSOR_IDLE_HOLD_SECS {
        1.0
    } else if dt < CURSOR_IDLE_HOLD_SECS + CURSOR_IDLE_FADE_SECS {
        1.0 - (dt - CURSOR_IDLE_HOLD_SECS) / CURSOR_IDLE_FADE_SECS
    } else {
        0.0
    }
}

fn cursor_needs_animation(state: &HudState, now: Instant) -> bool {
    let Some(ref c) = state.agent_cursor else {
        return false;
    };
    let move_dt = now.saturating_duration_since(c.moved_at).as_secs_f32();
    if move_dt <= CURSOR_GLIDE_SECS + 0.05 {
        return true;
    }
    if let Some(clicked_at) = c.clicked_at {
        if now.saturating_duration_since(clicked_at).as_secs_f32() <= CURSOR_RIPPLE_SECS + 0.05 {
            return true;
        }
    }
    if state.phase == HudPhase::Idle
        && move_dt >= CURSOR_IDLE_HOLD_SECS - 0.05
        && move_dt <= CURSOR_IDLE_HOLD_SECS + CURSOR_IDLE_FADE_SECS + 0.08
    {
        return true;
    }
    false
}

#[inline]
const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: (r as f32) / 255.0,
        g: (g as f32) / 255.0,
        b: (b as f32) / 255.0,
        a,
    }
}

pub fn phase_dot_color(phase: HudPhase) -> D2D1_COLOR_F {
    match phase {
        HudPhase::Idle => rgba(148, 163, 184, 1.0),
        HudPhase::Listening => rgba(16, 185, 129, 1.0),
        HudPhase::Thinking => rgba(56, 189, 248, 1.0),
        HudPhase::Acting => rgba(99, 102, 241, 1.0),
        HudPhase::RiskCountdown => rgba(245, 158, 11, 1.0),
        HudPhase::PausedKillSwitch => rgba(239, 68, 68, 1.0),
    }
}

fn default_phase_status(phase: HudPhase) -> &'static str {
    match phase {
        HudPhase::Idle => "Glide · Ready",
        HudPhase::Listening => "Listening...",
        HudPhase::Thinking => "Thinking...",
        HudPhase::Acting => "Acting...",
        HudPhase::RiskCountdown => "Confirm Action",
        HudPhase::PausedKillSwitch => "Paused",
    }
}

pub fn risk_progress_ratio(remaining_s: f32, total_s: f32) -> f32 {
    let denom = if total_s > 0.01 { total_s } else { 2.0 };
    (remaining_s / denom).clamp(0.0, 1.0)
}

/// Convert a virtual-desktop physical `RectPx` to monitor-local `(left, top, right, bottom)`
/// coordinates padded by `pad_px`. Returns `None` if invalid or completely outside `monitor_bounds`.
pub fn desktop_rect_to_monitor_local(
    rect: RectPx,
    monitor_bounds: RectPx,
    pad_px: i32,
) -> Option<(f32, f32, f32, f32)> {
    if rect.width() <= 0 || rect.height() <= 0 {
        return None;
    }
    let mon_w = monitor_bounds.width() as f32;
    let mon_h = monitor_bounds.height() as f32;
    if mon_w <= 2.0 || mon_h <= 2.0 {
        return None;
    }

    let l = (rect.left - monitor_bounds.left - pad_px) as f32;
    let t = (rect.top - monitor_bounds.top - pad_px) as f32;
    let r = (rect.right - monitor_bounds.left + pad_px) as f32;
    let b = (rect.bottom - monitor_bounds.top + pad_px) as f32;

    if r <= 0.0 || b <= 0.0 || l >= mon_w || t >= mon_h {
        return None;
    }

    let cl = l.clamp(1.0, mon_w - 2.0);
    let ct = t.clamp(1.0, mon_h - 2.0);
    let cr = r.clamp(cl + 1.0, mon_w - 1.0);
    let cb = b.clamp(ct + 1.0, mon_h - 1.0);
    Some((cl, ct, cr, cb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow};

    #[test]
    fn desktop_rect_maps_to_monitor_local_with_multi_monitor_offset() {
        let mon = RectPx {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let target = RectPx {
            left: 2020,
            top: 100,
            right: 2120,
            bottom: 140,
        };
        let mapped = desktop_rect_to_monitor_local(target, mon, 4).expect("inside monitor");
        assert_eq!(mapped, (96.0, 96.0, 204.0, 144.0));

        let off_monitor = RectPx {
            left: 100,
            top: 100,
            right: 200,
            bottom: 200,
        };
        assert!(desktop_rect_to_monitor_local(off_monitor, mon, 4).is_none());
        assert!((risk_progress_ratio(1.0, 2.0) - 0.5).abs() < 1e-6);
        assert!((risk_progress_ratio(1.0, 0.0) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn bar_button_hit_testing_identifies_mute_stop_close() {
        let w = 436.0;
        let h = 48.0;
        let layout = bar_button_layout(w, h);
        let mid_y = h * 0.5;
        assert_eq!(
            hit_test_bar_button((layout.mute.left + layout.mute.right) * 0.5, mid_y, w, h),
            Some(BarButton::Mute)
        );
        assert_eq!(
            hit_test_bar_button((layout.stop.left + layout.stop.right) * 0.5, mid_y, w, h),
            Some(BarButton::Stop)
        );
        assert_eq!(
            hit_test_bar_button((layout.close.left + layout.close.right) * 0.5, mid_y, w, h),
            Some(BarButton::Close)
        );
        assert_eq!(hit_test_bar_button(30.0, mid_y, w, h), None);
    }

    #[test]
    fn agent_cursor_interpolates_smoothly() {
        let t0 = Instant::now();
        let c = AgentCursorState {
            x: 300,
            y: 500,
            prev_x: 100,
            prev_y: 100,
            moved_at: t0,
            clicked_at: Some(t0),
            label: Some("Save".into()),
        };
        let (x0, y0) = interpolate_cursor_pos(&c, t0);
        assert!((x0 - 100.0).abs() < 1e-3);
        assert!((y0 - 100.0).abs() < 1e-3);

        let (x1, y1) = interpolate_cursor_pos(&c, t0 + Duration::from_millis(250));
        assert!((x1 - 300.0).abs() < 1e-3);
        assert!((y1 - 500.0).abs() < 1e-3);
    }

    #[test]
    fn live_direct2d_hud_creates_renders_excludes_capture_and_closes() {
        let before_fg = unsafe { GetForegroundWindow() };
        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 640,
            bottom: 360,
        };
        let guard = HudOverlayGuard::start(bounds).expect("start Direct2D HUD");
        let handle = guard.handle();
        assert!(
            handle.is_capture_excluded(),
            "HUD must verify WDA_EXCLUDEFROMCAPTURE"
        );
        let canvas_hwnd = HWND(handle.hwnd_raw() as *mut std::ffi::c_void);
        let bar_hwnd = HWND(handle.bar_hwnd_raw() as *mut std::ffi::c_void);
        assert!(unsafe { IsWindow(canvas_hwnd).as_bool() });
        assert!(unsafe { IsWindow(bar_hwnd).as_bool() });

        handle.set_response(
            "This is a full multi-line conversational response from Glide that should wrap cleanly inside the response card without ever being truncated.",
        );
        handle.set_agent_cursor(220, 140, true, Some("Save"));
        handle.set_target(
            "Click \"Save\"",
            Some(RectPx {
                left: 120,
                top: 90,
                right: 240,
                bottom: 130,
            }),
            Some("Save"),
        );
        std::thread::sleep(Duration::from_millis(40));

        handle.set_muted(true);
        assert!(handle.current_state().mic_muted);

        handle.set_risk_countdown(
            "click target 'Delete' matched high-impact verb 'delete'",
            1.2,
            2.0,
            Some(RectPx {
                left: 150,
                top: 110,
                right: 270,
                bottom: 150,
            }),
        );
        std::thread::sleep(Duration::from_millis(40));

        // Layered + WS_EX_NOACTIVATE must never steal foreground focus.
        let after_fg = unsafe { GetForegroundWindow() };
        assert_eq!(before_fg, after_fg);

        drop(guard);
        assert!(!unsafe { IsWindow(canvas_hwnd).as_bool() });
        assert!(!unsafe { IsWindow(bar_hwnd).as_bool() });
    }
}
