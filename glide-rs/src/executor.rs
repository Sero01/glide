use crate::capture::{AcquireOutcome, DxgiCapturer, FrameEncoder};
use crate::core::{
    normalized_to_physical, physical_to_normalized, Action, Config, EncodedFrame, ExecutionOutcome,
    ImageFormat, MouseButton, RawFrame, RectPx, UiElement, UiaSnapshot,
};
use crate::overlay::{HudHandle, HudPhase};
use crate::safety::{
    assess_risk, run_cancelable_risk_countdown, KillSwitch, RiskCountdownOutcome, RiskVerdict,
};
use crate::transport::{NearestElementHint, ToolFeedback};
use crate::uia::{resolve_click_target, CropZoomRefiner, SnapMode, SnapResolution, UiaIndex};
use anyhow::{anyhow, Context, Result};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, ERROR_ACCESS_DENIED, HANDLE, HGLOBAL, HWND, POINT,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE,
    VK_F1, VK_F10, VK_F11, VK_F12, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9,
    VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    WindowFromPoint, GA_ROOT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

pub const WHEEL_DELTA_NOTCH: i32 = 120;

static CURRENT_INTEGRITY_RID: OnceLock<u32> = OnceLock::new();

/// Enable strict Per-Monitor DPI v2 awareness for the current process.
/// Must be called before creating windows, querying monitor coordinates, or injecting input.
pub fn init_per_monitor_dpi_v2() -> Result<()> {
    let res = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    match res {
        Ok(()) => Ok(()),
        Err(err) => {
            // Win32 returns ERROR_ACCESS_DENIED when DPI awareness was already set
            // (for example, via manifest or an earlier call in the same process).
            if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                debug!("Process DPI awareness context was already initialized");
                Ok(())
            } else {
                Err(err).context("SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) failed")
            }
        }
    }
}

/// Map a physical screen pixel `(px, py)` onto Win32 `SendInput`
/// `[0..65535]` coordinates with `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn physical_to_virtual_absolute(
    px: i32,
    py: i32,
    virtual_left: i32,
    virtual_top: i32,
    virtual_width: i32,
    virtual_height: i32,
) -> (i32, i32) {
    let vw = (virtual_width - 1).max(1) as i64;
    let vh = (virtual_height - 1).max(1) as i64;
    let rel_x = (px - virtual_left).clamp(0, virtual_width - 1) as i64;
    let rel_y = (py - virtual_top).clamp(0, virtual_height - 1) as i64;

    let abs_x = ((rel_x * 65535 + vw / 2) / vw) as i32;
    let abs_y = ((rel_y * 65535 + vh / 2) / vh) as i32;
    (abs_x, abs_y)
}

fn current_virtual_desktop_rect() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (vx, vy, vw, vh)
    }
}

fn query_token_integrity_rid(process: HANDLE) -> std::result::Result<u32, windows::core::Error> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let res = (|| {
            let mut len = 0u32;
            let size_res = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut len);
            if len == 0 {
                if let Err(err) = size_res {
                    return Err(err);
                }
                return Err(windows::core::Error::from_win32());
            }
            let word_len = (len as usize).div_ceil(size_of::<u64>());
            let mut buf = vec![0u64; word_len];
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                len,
                &mut len,
            )?;
            let tml = buf.as_ptr() as *const TOKEN_MANDATORY_LABEL;
            let psid = (*tml).Label.Sid;
            let count_ptr = GetSidSubAuthorityCount(psid);
            if count_ptr.is_null() || *count_ptr == 0 {
                return Err(windows::core::Error::from_win32());
            }
            let count = *count_ptr;
            let rid_ptr = GetSidSubAuthority(psid, u32::from(count.saturating_sub(1)));
            if rid_ptr.is_null() {
                return Err(windows::core::Error::from_win32());
            }
            Ok(*rid_ptr)
        })();
        let _ = CloseHandle(token);
        res
    }
}

/// Cached mandatory integrity RID of the current process (e.g., `0x2000` = Medium, `0x3000` = High).
pub fn current_process_integrity_rid() -> u32 {
    *CURRENT_INTEGRITY_RID.get_or_init(|| {
        query_token_integrity_rid(unsafe { GetCurrentProcess() }).unwrap_or(0x2000)
    })
}

/// Detect whether `hwnd` (resolved to its top-level root window) belongs to a higher-integrity
/// process that UIPI will block a standard-privilege `SendInput` from reaching.
pub fn is_hwnd_uipi_blocked(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.0.is_null() {
            return false;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let target_hwnd = if root.0.is_null() { hwnd } else { root };
        let mut pid = 0u32;
        GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let proc = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(err) => return err.code() == ERROR_ACCESS_DENIED.to_hresult(),
        };
        let res = query_token_integrity_rid(proc);
        let _ = CloseHandle(proc);
        match res {
            Ok(target_rid) => target_rid > current_process_integrity_rid(),
            Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

/// Detect whether the foreground window belongs to a higher-integrity (elevated) process
/// that UIPI will block a standard-privilege `SendInput` from reaching.
pub fn is_foreground_window_uipi_blocked() -> bool {
    is_hwnd_uipi_blocked(unsafe { GetForegroundWindow() })
}

/// Detect whether the window under physical screen point `(px, py)` is at a higher integrity level.
pub fn is_point_uipi_blocked(px: i32, py: i32) -> bool {
    is_hwnd_uipi_blocked(unsafe { WindowFromPoint(POINT { x: px, y: py }) })
}

/// Interpret small LLM tool-call scroll counts (`1..=20`) as mouse wheel notches (`* 120`),
/// while passing through raw `WHEEL_DELTA` values directly.
pub fn normalize_wheel_delta(delta_y: i32) -> i32 {
    if delta_y != 0 && delta_y.abs() <= 20 {
        delta_y * WHEEL_DELTA_NOTCH
    } else {
        delta_y
    }
}

/// Local Win32 action executor with kill-switch checks, UIA grounding, UIPI elevation detection,
/// and hybrid `KEYEVENTF_UNICODE` + clipboard text injection.
pub struct Win32Executor {
    config: Config,
    kill_switch: Option<KillSwitch>,
    uia_index: Option<UiaIndex>,
    hud: Option<HudHandle>,
    barge_in: Option<Arc<AtomicBool>>,
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl Win32Executor {
    pub fn new(config: Config, kill_switch: Option<KillSwitch>) -> Self {
        Self {
            config,
            kill_switch,
            uia_index: None,
            hud: None,
            barge_in: None,
            cancel_flag: None,
        }
    }

    pub fn with_uia(mut self, uia: UiaIndex) -> Self {
        self.uia_index = Some(uia);
        self
    }

    pub fn with_hud(mut self, hud: HudHandle) -> Self {
        self.hud = Some(hud);
        self
    }

    pub fn with_barge_in(mut self, barge_in: Arc<AtomicBool>) -> Self {
        self.barge_in = Some(barge_in);
        self
    }

    pub fn with_cancel_flag(mut self, cancel_flag: Arc<AtomicBool>) -> Self {
        self.cancel_flag = Some(cancel_flag);
        self
    }

    fn check_kill_switch(&self) -> Option<ExecutionOutcome> {
        if let Some(ks) = &self.kill_switch {
            if ks.is_tripped() {
                return Some(ExecutionOutcome::AbortedByKillSwitch {
                    reason: ks
                        .trip_reason()
                        .unwrap_or_else(|| "physical kill switch tripped".to_string()),
                });
            }
        }
        None
    }

    /// Execute an `Action` mapped onto `monitor_bounds`, enforcing the local risk gate unless confirmed.
    #[allow(dead_code)]
    pub fn execute(&self, action: &Action, monitor_bounds: RectPx) -> ExecutionOutcome {
        self.execute_with_context(action, monitor_bounds, None, false)
    }

    fn prepare_click(
        &self,
        x: f32,
        y: f32,
        target_label: &Option<String>,
        control_type: &Option<String>,
        monitor_bounds: RectPx,
        target_uia: Option<&UiElement>,
        risk_confirmed: bool,
        allow_risk_countdown: bool,
    ) -> std::result::Result<(SnapResolution, (i32, i32), String, usize), ExecutionOutcome> {
        let (raw_px, raw_py) = normalized_to_physical(x, y, monitor_bounds);
        let (snap, fg_title, uia_count) = if let Some(uia) = &self.uia_index {
            let snapshot = uia.fresh_snapshot(
                Duration::from_millis(1200),
                Duration::from_millis(15),
            );
            let res = resolve_click_target(
                raw_px,
                raw_py,
                target_label.as_deref(),
                control_type.as_deref(),
                &snapshot,
            );
            (res, snapshot.foreground_title.clone(), snapshot.elements.len())
        } else {
            (
                SnapResolution {
                    raw_px: (raw_px, raw_py),
                    final_px: (raw_px, raw_py),
                    mode: SnapMode::UnsnappedRaw,
                    matched_element: None,
                    similarity: 0.0,
                    best_candidate: None,
                },
                String::new(),
                0,
            )
        };

        let (final_px, final_py) = snap.final_px;
        let target_box = snap
            .matched_element
            .as_ref()
            .map(|el| el.bounds)
            .or(target_uia.map(|el| el.bounds))
            .unwrap_or(RectPx {
                left: final_px - 18,
                top: final_py - 18,
                right: final_px + 18,
                bottom: final_py + 18,
            });
        let display_label = snap
            .matched_element
            .as_ref()
            .map(|el| el.name.as_str())
            .or(target_uia.map(|el| el.name.as_str()))
            .or(target_label.as_deref());

        let effective_uia = target_uia.or(snap.matched_element.as_ref());
        if self.config.enforce_risk_gate && !risk_confirmed {
            if let RiskVerdict::ConfirmRequired { reason } = assess_risk(
                &Action::Click {
                    x,
                    y,
                    target_label: target_label.clone(),
                    control_type: control_type.clone(),
                    button: MouseButton::Left,
                    double_click: false,
                },
                effective_uia,
            ) {
                if allow_risk_countdown {
                    if let Some(ref hud) = self.hud {
                        // Fail fast on elevated targets before showing a 2-second HUD countdown.
                        if is_point_uipi_blocked(final_px, final_py) {
                            warn!(
                                final_px,
                                final_py, "Target window under pointer is elevated (UIPI); blocking click before countdown"
                            );
                            return Err(ExecutionOutcome::BlockedElevatedWindow {
                                detail: format!(
                                    "Window at ({final_px}, {final_py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                                ),
                            });
                        }
                        match run_cancelable_risk_countdown(
                            Duration::from_millis(self.config.risk_countdown_ms),
                            &reason,
                            Some(target_box),
                            display_label,
                            Some(hud),
                            self.kill_switch.as_ref(),
                            self.barge_in.as_deref(),
                            self.cancel_flag.as_deref(),
                        ) {
                            RiskCountdownOutcome::Approved => {}
                            RiskCountdownOutcome::CancelledByKillSwitch { reason } => {
                                return Err(ExecutionOutcome::AbortedByKillSwitch { reason });
                            }
                            RiskCountdownOutcome::CancelledByVoiceBargeIn => {
                                return Err(ExecutionOutcome::BlockedByRiskGate {
                                    reason: format!(
                                        "cancelled by voice barge-in during risk countdown: {reason}"
                                    ),
                                });
                            }
                            RiskCountdownOutcome::CancelledByUser => {
                                return Err(ExecutionOutcome::BlockedByRiskGate {
                                    reason: format!(
                                        "cancelled by user stop during risk countdown: {reason}"
                                    ),
                                });
                            }
                        }
                    } else {
                        warn!(%reason, "Click blocked by 0 ms local risk gate");
                        return Err(ExecutionOutcome::BlockedByRiskGate { reason });
                    }
                } else {
                    warn!(%reason, "Click blocked by 0 ms local risk gate");
                    return Err(ExecutionOutcome::BlockedByRiskGate { reason });
                }
            }
        }

        if is_point_uipi_blocked(final_px, final_py) {
            warn!(
                final_px,
                final_py, "Target window under pointer is elevated (UIPI); blocking click"
            );
            return Err(ExecutionOutcome::BlockedElevatedWindow {
                detail: format!(
                    "Window at ({final_px}, {final_py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                ),
            });
        }

        if let Some(ref hud) = self.hud {
            let prefix = if allow_risk_countdown { "Click" } else { "Dry-Run Click" };
            let status = match display_label {
                Some(lbl) => format!("{prefix} \"{lbl}\""),
                None => format!("{prefix} ({final_px}, {final_py})"),
            };
            hud.set_target(status, Some(target_box), display_label);
            hud.set_agent_cursor(final_px, final_py, allow_risk_countdown, display_label);
        }

        Ok((snap, (raw_px, raw_py), fg_title, uia_count))
    }

    /// Evaluate grounding, Risk Gate, and UIPI checks for `action` without calling `SendInput`.
    /// Returns `(ExecutionOutcome, resolved_physical_point)`.
    pub fn dry_run_action(
        &self,
        action: &Action,
        monitor_bounds: RectPx,
    ) -> (ExecutionOutcome, Option<(i32, i32)>) {
        if let Some(aborted) = self.check_kill_switch() {
            return (aborted, None);
        }
        if !matches!(action, Action::Click { .. }) && self.config.enforce_risk_gate {
            if let RiskVerdict::ConfirmRequired { reason } = assess_risk(action, None) {
                return (ExecutionOutcome::BlockedByRiskGate { reason }, None);
            }
        }

        match action {
            Action::Click {
                x,
                y,
                target_label,
                control_type,
                ..
            } => {
                match self.prepare_click(
                    *x,
                    *y,
                    target_label,
                    control_type,
                    monitor_bounds,
                    None,
                    false,
                    false,
                ) {
                    Ok((snap, (raw_px, raw_py), fg_title, uia_count)) => {
                        let (final_px, final_py) = snap.final_px;
                        let detail = format!(
                            "DRY-RUN {}",
                            format_click_detail(&snap, raw_px, raw_py, &fg_title, uia_count)
                        );
                        (
                            ExecutionOutcome::Ok {
                                detail,
                                elapsed_ms: 0.0,
                            },
                            Some((final_px, final_py)),
                        )
                    }
                    Err(blocked) => (blocked, None),
                }
            }
            Action::Move { x, y } => {
                let (px, py) = normalized_to_physical(*x, *y, monitor_bounds);
                if is_point_uipi_blocked(px, py) {
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: format!(
                                "Window at ({px}, {py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                            ),
                        },
                        Some((px, py)),
                    );
                }
                (
                    ExecutionOutcome::Ok {
                        detail: format!("DRY-RUN move ({px}, {py})"),
                        elapsed_ms: 0.0,
                    },
                    Some((px, py)),
                )
            }
            Action::Scroll { x, y, delta_y } => {
                let (px, py) = normalized_to_physical(*x, *y, monitor_bounds);
                if is_point_uipi_blocked(px, py) {
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: format!(
                                "Window at ({px}, {py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                            ),
                        },
                        Some((px, py)),
                    );
                }
                (
                    ExecutionOutcome::Ok {
                        detail: format!("DRY-RUN scroll {} at ({px}, {py})", normalize_wheel_delta(*delta_y)),
                        elapsed_ms: 0.0,
                    },
                    Some((px, py)),
                )
            }
            Action::TypeText { text, press_enter } => {
                if is_foreground_window_uipi_blocked() {
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: "Foreground window runs at higher integrity (UIPI blocks standard-privilege SendInput)".to_string(),
                        },
                        None,
                    );
                }
                (
                    ExecutionOutcome::Ok {
                        detail: format!(
                            "DRY-RUN type {} chars (enter={press_enter})",
                            text.chars().count()
                        ),
                        elapsed_ms: 0.0,
                    },
                    None,
                )
            }
            Action::KeyChord { keys } => {
                if is_foreground_window_uipi_blocked() {
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: "Foreground window runs at higher integrity (UIPI blocks standard-privilege SendInput)".to_string(),
                        },
                        None,
                    );
                }
                (
                    ExecutionOutcome::Ok {
                        detail: format!("DRY-RUN key chord {}", keys.join("+")),
                        elapsed_ms: 0.0,
                    },
                    None,
                )
            }
        }
    }

    /// Execute an `Action` with optional UIA target metadata and explicit risk-gate confirmation.
    pub fn execute_with_context(
        &self,
        action: &Action,
        monitor_bounds: RectPx,
        target_uia: Option<&UiElement>,
        risk_confirmed: bool,
    ) -> ExecutionOutcome {
        self.execute_with_point(action, monitor_bounds, target_uia, risk_confirmed)
            .0
    }

    /// Execute an `Action` and return both [`ExecutionOutcome`] and the resolved physical target point
    /// (for Layer 3 post-action dirty-rect ROI settle).
    pub fn execute_with_point(
        &self,
        action: &Action,
        monitor_bounds: RectPx,
        target_uia: Option<&UiElement>,
        risk_confirmed: bool,
    ) -> (ExecutionOutcome, Option<(i32, i32)>) {
        if let Some(aborted) = self.check_kill_switch() {
            return (aborted, None);
        }

        if !matches!(action, Action::Click { .. }) && self.config.enforce_risk_gate && !risk_confirmed {
            if let RiskVerdict::ConfirmRequired { reason } = assess_risk(action, target_uia) {
                if let Some(ref hud) = self.hud {
                    if matches!(action, Action::TypeText { .. } | Action::KeyChord { .. })
                        && is_foreground_window_uipi_blocked()
                    {
                        warn!("Foreground window is elevated (UIPI); blocking action before countdown");
                        return (
                            ExecutionOutcome::BlockedElevatedWindow {
                                detail: "Foreground window runs at higher integrity (UIPI blocks standard-privilege SendInput)".to_string(),
                            },
                            None,
                        );
                    }
                    let action_label = match action {
                        Action::KeyChord { keys } => Some(keys.join("+")),
                        _ => None,
                    };
                    match run_cancelable_risk_countdown(
                        Duration::from_millis(self.config.risk_countdown_ms),
                        &reason,
                        None,
                        action_label.as_deref(),
                        Some(hud),
                        self.kill_switch.as_ref(),
                        self.barge_in.as_deref(),
                        self.cancel_flag.as_deref(),
                    ) {
                        RiskCountdownOutcome::Approved => {}
                        RiskCountdownOutcome::CancelledByKillSwitch { reason } => {
                            return (ExecutionOutcome::AbortedByKillSwitch { reason }, None);
                        }
                        RiskCountdownOutcome::CancelledByVoiceBargeIn => {
                            return (
                                ExecutionOutcome::BlockedByRiskGate {
                                    reason: format!(
                                        "cancelled by voice barge-in during risk countdown: {reason}"
                                    ),
                                },
                                None,
                            );
                        }
                        RiskCountdownOutcome::CancelledByUser => {
                            return (
                                ExecutionOutcome::BlockedByRiskGate {
                                    reason: format!(
                                        "cancelled by user stop during risk countdown: {reason}"
                                    ),
                                },
                                None,
                            );
                        }
                    }
                } else {
                    warn!(%reason, "Action blocked by 0 ms local risk gate");
                    return (ExecutionOutcome::BlockedByRiskGate { reason }, None);
                }
            }
        }

        let start = Instant::now();
        let mut action_point: Option<(i32, i32)> = None;
        let result = match action {
            Action::Click {
                x,
                y,
                target_label,
                control_type,
                button,
                double_click,
            } => {
                let (snap, (raw_px, raw_py), fg_title, uia_count) = match self.prepare_click(
                    *x,
                    *y,
                    target_label,
                    control_type,
                    monitor_bounds,
                    target_uia,
                    risk_confirmed,
                    true,
                ) {
                    Ok(res) => res,
                    Err(blocked) => return (blocked, None),
                };
                let (final_px, final_py) = snap.final_px;
                action_point = Some((final_px, final_py));
                self.click_physical(final_px, final_py, *button, *double_click)
                    .map(|_| format_click_detail(&snap, raw_px, raw_py, &fg_title, uia_count))
            }
            Action::Move { x, y } => {
                let (px, py) = normalized_to_physical(*x, *y, monitor_bounds);
                action_point = Some((px, py));
                if is_point_uipi_blocked(px, py) {
                    warn!(px, py, "Target window under pointer is elevated (UIPI); blocking move");
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: format!(
                                "Window at ({px}, {py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                            ),
                        },
                        action_point,
                    );
                }
                if let Some(ref hud) = self.hud {
                    hud.set_target(
                        format!("Move ({px}, {py})"),
                        Some(RectPx {
                            left: px - 18,
                            top: py - 18,
                            right: px + 18,
                            bottom: py + 18,
                        }),
                        None,
                    );
                    hud.set_agent_cursor(px, py, false, None);
                }
                self.move_physical(px, py)
                    .map(|_| format!("moved ({px}, {py})"))
            }
            Action::Scroll { x, y, delta_y } => {
                let (px, py) = normalized_to_physical(*x, *y, monitor_bounds);
                action_point = Some((px, py));
                if is_point_uipi_blocked(px, py) {
                    warn!(px, py, "Target window under pointer is elevated (UIPI); blocking scroll");
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: format!(
                                "Window at ({px}, {py}) runs at higher integrity (UIPI blocks standard-privilege SendInput)"
                            ),
                        },
                        action_point,
                    );
                }
                if let Some(ref hud) = self.hud {
                    hud.set_target(
                        format!("Scroll ({px}, {py})"),
                        Some(RectPx {
                            left: px - 18,
                            top: py - 18,
                            right: px + 18,
                            bottom: py + 18,
                        }),
                        None,
                    );
                    hud.set_agent_cursor(px, py, false, Some("Scroll"));
                }
                self.scroll_physical(px, py, *delta_y)
                    .map(|_| format!("scrolled {} at ({px}, {py})", normalize_wheel_delta(*delta_y)))
            }
            Action::TypeText { text, press_enter } => {
                if is_foreground_window_uipi_blocked() {
                    warn!("Foreground window is elevated (UIPI); blocking TypeText");
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: "Foreground window runs at higher integrity (UIPI blocks standard-privilege SendInput)".to_string(),
                        },
                        None,
                    );
                }
                if let Some(ref hud) = self.hud {
                    hud.set_status(
                        HudPhase::Acting,
                        format!("Typing {} chars", text.chars().count()),
                    );
                }
                self.type_text(text, *press_enter)
                    .map(|mode| format!("typed {} chars via {mode}", text.chars().count()))
            }
            Action::KeyChord { keys } => {
                if is_foreground_window_uipi_blocked() {
                    warn!("Foreground window is elevated (UIPI); blocking KeyChord");
                    return (
                        ExecutionOutcome::BlockedElevatedWindow {
                            detail: "Foreground window runs at higher integrity (UIPI blocks standard-privilege SendInput)".to_string(),
                        },
                        None,
                    );
                }
                if let Some(ref hud) = self.hud {
                    hud.set_status(HudPhase::Acting, format!("Keys: {}", keys.join("+")));
                }
                self.send_key_chord(keys)
                    .map(|_| format!("sent key chord {}", keys.join("+")))
            }
        };

        let outcome = match result {
            Ok(detail) => ExecutionOutcome::Ok {
                detail,
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            },
            Err(SendInputError::BlockedElevated(detail)) => {
                ExecutionOutcome::BlockedElevatedWindow { detail }
            }
            Err(SendInputError::KillSwitch(reason)) => {
                ExecutionOutcome::AbortedByKillSwitch { reason }
            }
            Err(SendInputError::Other(err)) => ExecutionOutcome::Error {
                message: format!("{err:#}"),
            },
        };
        (outcome, action_point)
    }

    pub fn move_physical(&self, px: i32, py: i32) -> std::result::Result<(), SendInputError> {
        let (vx, vy, vw, vh) = current_virtual_desktop_rect();
        let (abs_x, abs_y) = physical_to_virtual_absolute(px, py, vx, vy, vw, vh);
        let inputs = [mouse_input(
            abs_x,
            abs_y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )];
        self.send_inputs(&inputs)
    }

    pub fn click_physical(
        &self,
        px: i32,
        py: i32,
        button: MouseButton,
        double_click: bool,
    ) -> std::result::Result<(), SendInputError> {
        let (vx, vy, vw, vh) = current_virtual_desktop_rect();
        let (abs_x, abs_y) = physical_to_virtual_absolute(px, py, vx, vy, vw, vh);
        let (down_flag, up_flag) = match button {
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        };
        let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

        let inputs = [
            mouse_input(abs_x, abs_y, 0, move_flags),
            mouse_input(abs_x, abs_y, 0, down_flag),
            mouse_input(abs_x, abs_y, 0, up_flag),
        ];
        self.send_inputs(&inputs)?;

        if double_click {
            std::thread::sleep(Duration::from_millis(25));
            let second = [
                mouse_input(abs_x, abs_y, 0, down_flag),
                mouse_input(abs_x, abs_y, 0, up_flag),
            ];
            self.send_inputs(&second)?;
        }
        Ok(())
    }

    pub fn scroll_physical(
        &self,
        px: i32,
        py: i32,
        delta_y: i32,
    ) -> std::result::Result<(), SendInputError> {
        self.move_physical(px, py)?;
        let wheel_delta = normalize_wheel_delta(delta_y);
        let inputs = [mouse_input(0, 0, wheel_delta as u32, MOUSEEVENTF_WHEEL)];
        self.send_inputs(&inputs)
    }

    /// Hybrid text injection:
    /// - Short strings (`<= clipboard_paste_threshold` chars): `KEYEVENTF_UNICODE` via `SendInput`
    /// - Long strings (`> clipboard_paste_threshold` chars): save clipboard -> set UTF-16 -> `Ctrl+V` -> `clipboard_restore_delay_ms` -> restore/clear clipboard
    pub fn type_text(
        &self,
        text: &str,
        press_enter: bool,
    ) -> std::result::Result<&'static str, SendInputError> {
        let char_count = text.chars().count();
        let mode = if char_count <= self.config.clipboard_paste_threshold {
            self.type_unicode_direct(text)?;
            "unicode_sendinput"
        } else {
            self.type_via_clipboard_paste(text)?;
            "clipboard_paste"
        };

        if press_enter {
            if !text.is_empty() {
                // Allow Windows Start/Search (`SearchHost.exe`) or address-bar autocomplete
                // time to populate top match before sending Enter.
                let delay_ms = if is_shell_search_foreground(self.uia_index.as_ref()) {
                    220
                } else {
                    60
                };
                self.sleep_interruptible(Duration::from_millis(delay_ms))?;
            }
            self.send_key_chord(&["enter".to_string()])?;
        }
        Ok(mode)
    }

    fn sleep_interruptible(&self, total: Duration) -> std::result::Result<(), SendInputError> {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline {
            if let Some(ks) = &self.kill_switch {
                if ks.is_tripped() {
                    return Err(SendInputError::KillSwitch(
                        ks.trip_reason()
                            .unwrap_or_else(|| "physical kill switch tripped".to_string()),
                    ));
                }
            }
            if self
                .barge_in
                .as_deref()
                .is_some_and(|b| b.load(Ordering::Acquire))
            {
                return Err(SendInputError::Other(anyhow!(
                    "interrupted by voice barge-in"
                )));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            std::thread::sleep(rem.min(Duration::from_millis(20)));
        }
        Ok(())
    }

    fn type_unicode_direct(&self, text: &str) -> std::result::Result<(), SendInputError> {
        let chars: Vec<char> = text.chars().filter(|&ch| ch != '\r').collect();
        if chars.is_empty() {
            return Ok(());
        }
        let pace_chars = chars.len() > 1;
        for (idx, ch) in chars.iter().enumerate() {
            if *ch == '\n' {
                let inputs = [vk_key_input(VK_RETURN, false), vk_key_input(VK_RETURN, true)];
                self.send_inputs(&inputs)?;
            } else {
                let mut utf16 = [0u16; 2];
                let mut inputs = Vec::with_capacity(4);
                for unit in ch.encode_utf16(&mut utf16).iter().copied() {
                    inputs.push(unicode_key_input(unit, false));
                    inputs.push(unicode_key_input(unit, true));
                }
                if !inputs.is_empty() {
                    self.send_inputs(&inputs)?;
                }
            }
            if pace_chars && idx + 1 < chars.len() {
                self.sleep_interruptible(Duration::from_millis(3))?;
            }
        }
        Ok(())
    }

    fn type_via_clipboard_paste(&self, text: &str) -> std::result::Result<(), SendInputError> {
        let saved = read_clipboard_unicode().ok().flatten();
        write_clipboard_unicode(text).map_err(SendInputError::Other)?;

        let paste_res = self.send_key_chord(&["ctrl".to_string(), "v".to_string()]);
        std::thread::sleep(Duration::from_millis(self.config.clipboard_restore_delay_ms));

        // Best-effort clipboard restore or clear regardless of paste result.
        match saved {
            Some(prev) => {
                if let Err(err) = write_clipboard_unicode(&prev) {
                    warn!(error = %err, "Failed to restore previous clipboard text");
                }
            }
            None => {
                if let Err(err) = clear_clipboard() {
                    warn!(error = %err, "Failed to clear temporary clipboard text");
                }
            }
        }
        paste_res
    }

    pub fn send_key_chord(&self, keys: &[String]) -> std::result::Result<(), SendInputError> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut vks = Vec::with_capacity(keys.len());
        for key in keys {
            let vk = parse_virtual_key(key)
                .ok_or_else(|| SendInputError::Other(anyhow!("Unknown key name: '{key}'")))?;
            vks.push(vk);
        }

        if vks.len() == 1 {
            let down = [vk_key_input(vks[0], false)];
            let up = [vk_key_input(vks[0], true)];
            self.send_inputs(&down)?;
            std::thread::sleep(Duration::from_millis(12));
            // Always send key-up directly so a mid-chord kill switch never leaves a key stuck down.
            unsafe {
                let _ = SendInput(&up, size_of::<INPUT>() as i32);
            }
            if let Some(ks) = &self.kill_switch {
                if ks.is_tripped() {
                    return Err(SendInputError::KillSwitch(
                        ks.trip_reason()
                            .unwrap_or_else(|| "physical kill switch tripped".to_string()),
                    ));
                }
            }
            return Ok(());
        }

        let modifiers = &vks[..vks.len() - 1];
        let trigger = vks[vks.len() - 1];
        let mod_downs: Vec<INPUT> = modifiers.iter().map(|&vk| vk_key_input(vk, false)).collect();
        let mod_ups: Vec<INPUT> = modifiers
            .iter()
            .rev()
            .map(|&vk| vk_key_input(vk, true))
            .collect();

        self.send_inputs(&mod_downs)?;
        std::thread::sleep(Duration::from_millis(15));

        let trigger_res = if self
            .kill_switch
            .as_ref()
            .is_some_and(|ks| ks.is_tripped())
        {
            Err(SendInputError::KillSwitch(
                self.kill_switch
                    .as_ref()
                    .and_then(|ks| ks.trip_reason())
                    .unwrap_or_else(|| "physical kill switch tripped".to_string()),
            ))
        } else {
            let trig_inputs = [vk_key_input(trigger, false), vk_key_input(trigger, true)];
            let res = self.send_inputs(&trig_inputs);
            std::thread::sleep(Duration::from_millis(10));
            res
        };

        // Guaranteed modifier release regardless of trigger outcome or kill switch.
        unsafe {
            let _ = SendInput(&mod_ups, size_of::<INPUT>() as i32);
        }

        trigger_res
    }

    fn send_inputs(&self, inputs: &[INPUT]) -> std::result::Result<(), SendInputError> {
        if let Some(ks) = &self.kill_switch {
            if ks.is_tripped() {
                return Err(SendInputError::KillSwitch(
                    ks.trip_reason()
                        .unwrap_or_else(|| "physical kill switch tripped".to_string()),
                ));
            }
        }
        if inputs.is_empty() {
            return Ok(());
        }

        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED || sent == 0 {
                return Err(SendInputError::BlockedElevated(format!(
                    "SendInput sent {sent}/{} events (GetLastError={})",
                    inputs.len(),
                    err.0
                )));
            }
            return Err(SendInputError::Other(anyhow!(
                "SendInput partial send {sent}/{} (GetLastError={})",
                inputs.len(),
                err.0
            )));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum SendInputError {
    BlockedElevated(String),
    KillSwitch(String),
    Other(anyhow::Error),
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_key_input(utf16_unit: u16, key_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: utf16_unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn vk_key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as u16;
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_key(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn is_extended_key(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_DELETE
            | VK_LWIN
            | VK_RWIN
    )
}

fn format_click_detail(
    snap: &SnapResolution,
    raw_px: i32,
    raw_py: i32,
    fg_title: &str,
    uia_count: usize,
) -> String {
    let (final_px, final_py) = snap.final_px;
    match &snap.matched_element {
        Some(el) => format!(
            "clicked ({final_px}, {final_py}) [raw=({raw_px}, {raw_py}) mode={:?} sim={:.2} matched={} {:?} fg={:?} uia_n={uia_count}]",
            snap.mode, snap.similarity, el.control_type, el.name, fg_title
        ),
        None => match &snap.best_candidate {
            Some(cand) => format!(
                "clicked ({final_px}, {final_py}) [raw=({raw_px}, {raw_py}) mode={:?} fg={:?} uia_n={uia_count} best_candidate={} {:?} sim={:.2} dist={:.0}px]",
                snap.mode, fg_title, cand.control_type, cand.name, cand.similarity, cand.distance_px
            ),
            None => format!(
                "clicked ({final_px}, {final_py}) [raw=({raw_px}, {raw_py}) mode={:?} fg={:?} uia_n={uia_count}]",
                snap.mode, fg_title
            ),
        },
    }
}

fn is_shell_search_foreground(uia: Option<&UiaIndex>) -> bool {
    let fg_hwnd = unsafe { GetForegroundWindow() };
    if !fg_hwnd.0.is_null() {
        let mut class_buf = [0u16; 128];
        let len = unsafe { GetClassNameW(fg_hwnd, &mut class_buf) };
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            if matches!(
                class_name.as_str(),
                "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow"
            ) {
                return true;
            }
        }
    }
    uia.is_some_and(|u| {
        let title = u.latest().foreground_title.trim().to_ascii_lowercase();
        matches!(title.as_str(), "search" | "start")
    })
}

pub fn parse_virtual_key(name: &str) -> Option<VIRTUAL_KEY> {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "ctrl" | "control" => Some(VK_CONTROL),
        "alt" | "menu" => Some(VK_MENU),
        "shift" => Some(VK_SHIFT),
        "win" | "meta" | "super" => Some(VK_LWIN),
        "enter" | "return" => Some(VK_RETURN),
        "tab" => Some(VK_TAB),
        "esc" | "escape" => Some(VK_ESCAPE),
        "backspace" | "bksp" => Some(VK_BACK),
        "delete" | "del" => Some(VK_DELETE),
        "space" => Some(VK_SPACE),
        "left" => Some(VK_LEFT),
        "right" => Some(VK_RIGHT),
        "up" => Some(VK_UP),
        "down" => Some(VK_DOWN),
        "home" => Some(VK_HOME),
        "end" => Some(VK_END),
        "pageup" | "pgup" => Some(VK_PRIOR),
        "pagedown" | "pgdn" => Some(VK_NEXT),
        "f1" => Some(VK_F1),
        "f2" => Some(VK_F2),
        "f3" => Some(VK_F3),
        "f4" => Some(VK_F4),
        "f5" => Some(VK_F5),
        "f6" => Some(VK_F6),
        "f7" => Some(VK_F7),
        "f8" => Some(VK_F8),
        "f9" => Some(VK_F9),
        "f10" => Some(VK_F10),
        "f11" => Some(VK_F11),
        "f12" => Some(VK_F12),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some(VIRTUAL_KEY(u16::from(b.to_ascii_uppercase())))
            } else if b.is_ascii_digit() {
                Some(VIRTUAL_KEY(u16::from(b)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn open_clipboard_with_retry() -> Result<()> {
    let mut last_err = None;
    for attempt in 0..4 {
        match unsafe { OpenClipboard(HWND::default()) } {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    Err(last_err.expect("at least one OpenClipboard attempt"))
        .context("OpenClipboard failed after retries")
}

/// Clear all formats from the Windows clipboard.
pub fn clear_clipboard() -> Result<()> {
    open_clipboard_with_retry()?;
    let res = unsafe { EmptyClipboard().context("EmptyClipboard failed") };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

/// Read current UTF-16 text from the Windows clipboard, if present.
pub fn read_clipboard_unicode() -> Result<Option<String>> {
    open_clipboard_with_retry()?;
    unsafe {
        let result = (|| -> Result<Option<String>> {
            let handle = match GetClipboardData(u32::from(CF_UNICODETEXT.0)) {
                Ok(h) => h,
                Err(_) => return Ok(None),
            };
            if handle.0.is_null() {
                return Ok(None);
            }
            let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if ptr.is_null() {
                return Ok(None);
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            Ok(Some(text))
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Write UTF-16 null-terminated text to the Windows clipboard.
pub fn write_clipboard_unicode(text: &str) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * size_of::<u16>();

    open_clipboard_with_retry()?;
    unsafe {
        let res = (|| -> Result<()> {
            EmptyClipboard().context("EmptyClipboard failed")?;
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len).context("GlobalAlloc failed")?;
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                let _ = GlobalFree(hmem);
                return Err(anyhow!("GlobalLock returned null"));
            }
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
            let _ = GlobalUnlock(hmem);
            if let Err(err) = SetClipboardData(u32::from(CF_UNICODETEXT.0), HANDLE(hmem.0)) {
                let _ = GlobalFree(hmem);
                return Err(err).context("SetClipboardData failed");
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        res
    }
}

/// Output of the Layer 3 Post-Action Visual Settle Gate.
#[derive(Debug, Clone)]
pub struct PostActionSettleResult {
    pub feedback: ToolFeedback,
    pub settled_frame: Option<EncodedFrame>,
    pub settle_ms: f64,
}

/// Compute the monitor-local ROI watched for DXGI dirty-rect changes (`160x160` around pointer clicks,
/// or full monitor for keyboard actions).
pub fn compute_settle_roi(
    action: &Action,
    clicked_px: Option<(i32, i32)>,
    monitor_bounds: RectPx,
) -> RectPx {
    let mon_w = monitor_bounds.width();
    let mon_h = monitor_bounds.height();
    let is_pointer = matches!(
        action,
        Action::Click { .. } | Action::Move { .. } | Action::Scroll { .. }
    );
    if is_pointer {
        if let Some((cx, cy)) = clicked_px {
            let lx = cx - monitor_bounds.left;
            let ly = cy - monitor_bounds.top;
            return RectPx {
                left: (lx - 80).max(0),
                top: (ly - 80).max(0),
                right: (lx + 80).min(mon_w),
                bottom: (ly + 80).min(mon_h),
            };
        }
    }
    RectPx {
        left: 0,
        top: 0,
        right: mon_w,
        bottom: mon_h,
    }
}

/// Determine whether DXGI dirty rectangles represent a meaningful visual change:
/// intersecting `roi` or covering at least `2,500 px^2` elsewhere (e.g., a modal/banner repaint)
/// while ignoring tiny `2x16` blinking carets outside the action ROI.
pub fn frame_has_meaningful_visual_change(dirty_rects: &[RectPx], roi: &RectPx) -> bool {
    dirty_rects
        .iter()
        .any(|r| r.intersects(roi) || r.area() >= 2_500)
}

/// Check whether foreground UIA window, title, focus, or element count changed vs `pre_uia`.
pub fn has_uia_changed(pre_uia: Option<&UiaSnapshot>, cur_uia: Option<&UiaSnapshot>) -> bool {
    let (Some(pre), Some(cur)) = (pre_uia, cur_uia) else {
        return false;
    };
    cur.foreground_hwnd != pre.foreground_hwnd
        || cur.foreground_title != pre.foreground_title
        || cur.focused_control != pre.focused_control
        || cur.elements.len() != pre.elements.len()
}

/// Return up to `limit` closest enabled on-screen UIA controls to `ref_px`,
/// normalized to `[0..1000]` relative to `monitor_bounds`.
pub fn nearest_uia_hints(
    snapshot: &UiaSnapshot,
    ref_px: (i32, i32),
    monitor_bounds: RectPx,
    limit: usize,
) -> Vec<NearestElementHint> {
    let mut ranked: Vec<(f32, &UiElement)> = snapshot
        .elements
        .iter()
        .filter(|el| el.is_enabled && !el.is_offscreen && !el.name.trim().is_empty())
        .map(|el| {
            let (cx, cy) = el.bounds.center();
            let dist = ((cx - ref_px.0) as f32).hypot((cy - ref_px.1) as f32);
            (dist, el)
        })
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0));

    ranked
        .into_iter()
        .take(limit)
        .map(|(_, el)| {
            let (cx, cy) = el.bounds.center();
            let (nx, ny) = physical_to_normalized(cx, cy, monitor_bounds);
            NearestElementHint {
                label: el.name.clone(),
                control_type: el.control_type.clone(),
                x_norm: nx.round() as i32,
                y_norm: ny.round() as i32,
            }
        })
        .collect()
}

fn outcome_status_and_detail(outcome: &ExecutionOutcome) -> (&'static str, String) {
    match outcome {
        ExecutionOutcome::Ok { detail, .. } => ("ok", detail.clone()),
        ExecutionOutcome::BlockedElevatedWindow { detail } => {
            ("blocked_elevated_window", detail.clone())
        }
        ExecutionOutcome::AbortedByKillSwitch { reason } => {
            ("aborted_by_kill_switch", reason.clone())
        }
        ExecutionOutcome::BlockedByRiskGate { reason } => ("blocked_by_risk_gate", reason.clone()),
        ExecutionOutcome::Error { message } => ("error", message.clone()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_feedback_from_observation(
    call_id: &str,
    tool_name: &str,
    extra_calls: Vec<(String, String)>,
    outcome: &ExecutionOutcome,
    cur_uia: Option<&UiaSnapshot>,
    saw_visual_change: bool,
    saw_uia_change: bool,
    clicked_px: Option<(i32, i32)>,
    monitor_bounds: RectPx,
) -> ToolFeedback {
    let foreground_window = cur_uia
        .map(|s| s.foreground_title.trim().to_string())
        .filter(|t| !t.is_empty());
    let focused_control = cur_uia.and_then(|s| s.focused_control.clone());

    if !matches!(outcome, ExecutionOutcome::Ok { .. }) {
        let (status, detail) = outcome_status_and_detail(outcome);
        return ToolFeedback {
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            status: status.to_string(),
            foreground_window,
            focused_control,
            screen_updated: false,
            detail,
            nearest_elements: Vec::new(),
            extra_calls_to_ack: extra_calls,
        };
    }

    let (_, detail) = outcome_status_and_detail(outcome);
    let screen_updated = saw_visual_change || saw_uia_change;
    let ref_px = clicked_px.unwrap_or_else(|| monitor_bounds.center());
    let unsnapped_click = tool_name == "click"
        && (detail.contains("mode=UnsnappedRaw") || detail.contains("mode=NeedsCropZoom"));
    let nearest_elements = if !screen_updated || unsnapped_click {
        cur_uia
            .map(|s| nearest_uia_hints(s, ref_px, monitor_bounds, 5))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if screen_updated {
        ToolFeedback {
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            status: "ok".to_string(),
            foreground_window,
            focused_control,
            screen_updated: true,
            detail,
            nearest_elements,
            extra_calls_to_ack: extra_calls,
        }
    } else {
        ToolFeedback {
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            status: "no_effect".to_string(),
            foreground_window,
            focused_control,
            screen_updated: false,
            detail: format!("{detail} (no visual or UIA change detected)"),
            nearest_elements,
            extra_calls_to_ack: extra_calls,
        }
    }
}

/// Layer 3 Post-Action Visual Settle Gate:
/// Watches DXGI dirty rects around the click ROI (or whole monitor for keyboard actions) and UIA deltas
/// after a `50 ms` minimum paint settle up to a `260 ms` total cap, returning the settled frame and
/// structured [`ToolFeedback`] (`status = "ok"` or `"no_effect"` + up to 5 nearest UIA elements).
#[allow(clippy::too_many_arguments)]
pub fn settle_post_action(
    capturer: &mut DxgiCapturer,
    encoder: &mut FrameEncoder,
    uia: Option<&UiaIndex>,
    pre_uia: Option<&UiaSnapshot>,
    action: &Action,
    outcome: &ExecutionOutcome,
    call_id: &str,
    tool_name: &str,
    extra_calls: Vec<(String, String)>,
    clicked_px: Option<(i32, i32)>,
    monitor_bounds: RectPx,
    format: ImageFormat,
    kill_switch: Option<&KillSwitch>,
    barge_in: Option<&AtomicBool>,
) -> Result<PostActionSettleResult> {
    let settle_start = Instant::now();

    if !matches!(outcome, ExecutionOutcome::Ok { .. }) {
        let raw = capturer.capture_or_cached(20)?;
        let encoded = encoder.encode_or_cached(&raw, format)?;
        let cur_uia = uia.map(|u| u.latest());
        let feedback = build_feedback_from_observation(
            call_id,
            tool_name,
            extra_calls,
            outcome,
            cur_uia.as_deref(),
            false,
            false,
            clicked_px,
            monitor_bounds,
        );
        return Ok(PostActionSettleResult {
            feedback,
            settled_frame: Some(encoded),
            settle_ms: settle_start.elapsed().as_secs_f64() * 1000.0,
        });
    }

    if let Some(u) = uia {
        u.request_refresh();
    }

    let mut aborted_reason: Option<ExecutionOutcome> = None;
    let mut barged_in = false;

    // 50 ms minimum paint settle in 10 ms slices so kill-switch / voice barge-in aborts stay <10 ms.
    let min_settle_end = settle_start + Duration::from_millis(50);
    while Instant::now() < min_settle_end {
        if let Some(ks) = kill_switch {
            if ks.is_tripped() {
                aborted_reason = Some(ExecutionOutcome::AbortedByKillSwitch {
                    reason: ks
                        .trip_reason()
                        .unwrap_or_else(|| "physical kill switch tripped during settle".to_string()),
                });
                break;
            }
        }
        if barge_in.is_some_and(|b| b.load(Ordering::Acquire)) {
            barged_in = true;
            break;
        }
        let rem = min_settle_end.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(10)));
    }

    let roi = compute_settle_roi(action, clicked_px, monitor_bounds);
    let total_deadline = settle_start + Duration::from_millis(260);
    let mut saw_visual_change = false;
    let mut saw_uia_change = has_uia_changed(pre_uia, uia.map(|u| u.latest()).as_deref());
    let mut latest_raw: Option<RawFrame> = None;

    if aborted_reason.is_none() && !barged_in {
        while Instant::now() < total_deadline {
            if let Some(ks) = kill_switch {
                if ks.is_tripped() {
                    aborted_reason = Some(ExecutionOutcome::AbortedByKillSwitch {
                        reason: ks.trip_reason().unwrap_or_else(|| {
                            "physical kill switch tripped during settle".to_string()
                        }),
                    });
                    break;
                }
            }
            if barge_in.is_some_and(|b| b.load(Ordering::Acquire)) {
                barged_in = true;
                break;
            }

            if !saw_uia_change {
                saw_uia_change = has_uia_changed(pre_uia, uia.map(|u| u.latest()).as_deref());
            }

            match capturer.acquire_next_frame(35)? {
                AcquireOutcome::Frame(raw) => {
                    if frame_has_meaningful_visual_change(&raw.dirty_rects, &roi) {
                        saw_visual_change = true;
                    }
                    latest_raw = Some(raw);
                }
                AcquireOutcome::Timeout => {
                    if !saw_uia_change {
                        saw_uia_change =
                            has_uia_changed(pre_uia, uia.map(|u| u.latest()).as_deref());
                    }
                    if saw_visual_change || saw_uia_change {
                        break;
                    }
                }
            }
        }
    }

    let final_raw = match latest_raw {
        Some(r) => r,
        None => capturer.capture_or_cached(20)?,
    };
    let encoded = encoder.encode(&final_raw, format)?;
    let cur_uia = uia.map(|u| u.latest());
    if !saw_uia_change {
        saw_uia_change = has_uia_changed(pre_uia, cur_uia.as_deref());
    }

    let effective_outcome = match aborted_reason {
        Some(abort) => abort,
        None if barged_in => {
            let (_, base_detail) = outcome_status_and_detail(outcome);
            ExecutionOutcome::Ok {
                detail: format!("{base_detail} (settle cut short by voice barge-in)"),
                elapsed_ms: settle_start.elapsed().as_secs_f64() * 1000.0,
            }
        }
        None => outcome.clone(),
    };

    let feedback = build_feedback_from_observation(
        call_id,
        tool_name,
        extra_calls,
        &effective_outcome,
        cur_uia.as_deref(),
        saw_visual_change,
        saw_uia_change,
        clicked_px,
        monitor_bounds,
    );

    let settle_ms = settle_start.elapsed().as_secs_f64() * 1000.0;
    debug!(
        call_id,
        status = %feedback.status,
        saw_visual_change,
        saw_uia_change,
        settle_ms = format!("{settle_ms:.2}"),
        "Layer 3 post-action settle complete"
    );

    Ok(PostActionSettleResult {
        feedback,
        settled_frame: Some(encoded),
        settle_ms,
    })
}

/// Async Layer 2 crop-zoom integration helper:
/// When `action` is `Action::Click` whose UIA lookup resolves to [`SnapMode::NeedsCropZoom`]
/// and both `raw_frame` and `refiner` are available, slices a native `320x320` `10x10` micro-grid
/// PNG around the raw click, queries `refiner.refine_crop`, and maps the refined point back to
/// `[0..1000]` monitor-normalized coordinates before `Win32Executor::execute_with_context` runs.
pub async fn maybe_refine_click_crop_zoom(
    action: &Action,
    monitor_bounds: RectPx,
    uia: Option<&UiaIndex>,
    raw_frame: Option<&RawFrame>,
    encoder: &FrameEncoder,
    refiner: Option<&dyn CropZoomRefiner>,
) -> Action {
    let Action::Click {
        x,
        y,
        target_label,
        control_type,
        button,
        double_click,
    } = action
    else {
        return action.clone();
    };

    let (Some(raw), Some(refiner)) = (raw_frame, refiner) else {
        return action.clone();
    };

    let (raw_px, raw_py) = normalized_to_physical(*x, *y, monitor_bounds);
    let needs_zoom = match uia {
        Some(u) => {
            let snap = u.fresh_snapshot(Duration::from_millis(1200), Duration::from_millis(15));
            let res = resolve_click_target(
                raw_px,
                raw_py,
                target_label.as_deref(),
                control_type.as_deref(),
                &snap,
            );
            res.mode == SnapMode::NeedsCropZoom
        }
        None => true,
    };
    if !needs_zoom {
        return action.clone();
    }

    let patch = match encoder.crop_native_grid_png(raw, raw_px, raw_py, 320) {
        Ok(p) => p,
        Err(err) => {
            warn!(error = %err, "Failed to slice 320x320 crop-zoom patch");
            return action.clone();
        }
    };

    match refiner
        .refine_crop(&patch.png_bytes, target_label.as_deref(), control_type.as_deref())
        .await
    {
        Ok(refined) if refined.x.is_finite() && refined.y.is_finite() => {
            let (refined_px, refined_py) =
                FrameEncoder::map_crop_norm_to_desktop(patch.desktop_rect, refined.x, refined.y);
            let (nx, ny) = physical_to_normalized(refined_px, refined_py, monitor_bounds);
            info!(
                raw_px,
                raw_py,
                refined_px,
                refined_py,
                confidence = refined.confidence,
                "Layer 2 crop-zoom refined non-UIA target coordinates"
            );
            Action::Click {
                x: nx,
                y: ny,
                target_label: target_label.clone(),
                control_type: control_type.clone(),
                button: *button,
                double_click: *double_click,
            }
        }
        Ok(_) => action.clone(),
        Err(err) => {
            warn!(error = %err, "Layer 2 crop-zoom refiner call failed; keeping raw coordinates");
            action.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_absolute_mapping_handles_single_and_multi_monitor() {
        // Primary 1920x1080
        assert_eq!(physical_to_virtual_absolute(0, 0, 0, 0, 1920, 1080), (0, 0));
        assert_eq!(
            physical_to_virtual_absolute(1919, 1079, 0, 0, 1920, 1080),
            (65535, 65535)
        );
        // Dual 1920x1080 with left monitor at x = -1920
        assert_eq!(
            physical_to_virtual_absolute(-1920, 0, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            physical_to_virtual_absolute(1919, 1079, -1920, 0, 3840, 1080),
            (65535, 65535)
        );
    }

    #[test]
    fn parses_common_key_names() {
        assert_eq!(parse_virtual_key("ctrl"), Some(VK_CONTROL));
        assert_eq!(parse_virtual_key("V"), Some(VIRTUAL_KEY(b'V' as u16)));
        assert_eq!(parse_virtual_key("F4"), Some(VK_F4));
        assert_eq!(parse_virtual_key("unknown_key"), None);
    }

    #[test]
    fn clipboard_unicode_round_trip_preserves_original() {
        let original = read_clipboard_unicode().ok().flatten();
        let probe = "glide-rs UTF-16 probe: café 日本語 ✓";
        write_clipboard_unicode(probe).expect("write clipboard");
        let read_back = read_clipboard_unicode().expect("read clipboard");
        assert_eq!(read_back.as_deref(), Some(probe));
        match original {
            Some(prev) => {
                let _ = write_clipboard_unicode(&prev);
            }
            None => {
                let _ = clear_clipboard();
            }
        }
    }

    #[test]
    fn queries_current_process_integrity_rid() {
        assert!(current_process_integrity_rid() >= 0x1000);
        assert!(!is_hwnd_uipi_blocked(HWND::default()));
    }

    #[test]
    fn executor_blocks_unconfirmed_high_risk_actions() {
        let cfg = Config {
            enforce_risk_gate: true,
            ..Config::default()
        };
        let exec = Win32Executor::new(cfg, None);
        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        let alt_f4 = Action::KeyChord {
            keys: vec!["Alt".into(), "F4".into()],
        };
        assert!(matches!(
            exec.execute_with_context(&alt_f4, bounds, None, false),
            ExecutionOutcome::BlockedByRiskGate { .. }
        ));

        let delete_click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Delete File".to_string()),
            control_type: Some("Button".to_string()),
            button: MouseButton::Left,
            double_click: false,
        };
        assert!(matches!(
            exec.execute_with_context(&delete_click, bounds, None, false),
            ExecutionOutcome::BlockedByRiskGate { .. }
        ));
    }

    #[test]
    fn executor_blocks_unlabeled_click_on_high_risk_uia_element() {
        use crate::core::UiaSnapshot;

        let uia = UiaIndex::new();
        uia.publish(UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Settings".to_string(),
            focused_control: None,
            elements: vec![UiElement {
                name: "Delete Account".to_string(),
                control_type: "Button".to_string(),
                automation_id: String::new(),
                bounds: RectPx {
                    left: 900,
                    top: 500,
                    right: 1020,
                    bottom: 560,
                },
                is_enabled: true,
                is_offscreen: false,
            }],
            captured_at: Some(Instant::now()),
            scan_ms: 1.0,
        });

        let cfg = Config {
            enforce_risk_gate: true,
            ..Config::default()
        };
        let exec = Win32Executor::new(cfg, None).with_uia(uia);
        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        // Unlabeled click inside the "Delete Account" button must be caught via UIA grounding.
        let unlabeled = Action::Click {
            x: 500.0,
            y: 490.0,
            target_label: None,
            control_type: None,
            button: MouseButton::Left,
            double_click: false,
        };
        assert!(matches!(
            exec.execute_with_context(&unlabeled, bounds, None, false),
            ExecutionOutcome::BlockedByRiskGate { .. }
        ));
    }

    #[test]
    fn normalizes_scroll_wheel_deltas() {
        assert_eq!(normalize_wheel_delta(0), 0);
        assert_eq!(normalize_wheel_delta(3), 360);
        assert_eq!(normalize_wheel_delta(-5), -600);
        assert_eq!(normalize_wheel_delta(20), 2400);
        assert_eq!(normalize_wheel_delta(-20), -2400);
        assert_eq!(normalize_wheel_delta(120), 120);
        assert_eq!(normalize_wheel_delta(-240), -240);
    }

    #[test]
    fn post_action_settle_roi_and_no_effect_nearest_elements_work() {
        let bounds = RectPx {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Export".into()),
            control_type: Some("Button".into()),
            button: MouseButton::Left,
            double_click: false,
        };
        let roi = compute_settle_roi(&click, Some((2880, 540)), bounds);
        assert_eq!(
            roi,
            RectPx {
                left: 880,
                top: 460,
                right: 1040,
                bottom: 620,
            }
        );

        let typing = Action::TypeText {
            text: "abc".into(),
            press_enter: false,
        };
        assert_eq!(
            compute_settle_roi(&typing, None, bounds),
            RectPx {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        );

        let pre = UiaSnapshot {
            foreground_hwnd: 10,
            foreground_title: "Workspace".into(),
            focused_control: Some("Edit: Search".into()),
            elements: vec![UiElement {
                name: "Export CSV".into(),
                control_type: "Button".into(),
                automation_id: String::new(),
                bounds: RectPx {
                    left: 2800,
                    top: 500,
                    right: 2900,
                    bottom: 530,
                },
                is_enabled: true,
                is_offscreen: false,
            }],
            captured_at: Some(Instant::now()),
            scan_ms: 4.0,
        };
        let mut cur_diff = pre.clone();
        cur_diff.focused_control = Some("Button: Export CSV".into());
        assert!(has_uia_changed(Some(&pre), Some(&cur_diff)));
        assert!(!has_uia_changed(Some(&pre), Some(&pre)));

        let ok_outcome = ExecutionOutcome::Ok {
            detail: "clicked".into(),
            elapsed_ms: 2.0,
        };
        let no_eff = build_feedback_from_observation(
            "call_1",
            "click",
            vec![("call_2".into(), "type_text".into())],
            &ok_outcome,
            Some(&pre),
            false,
            false,
            Some((2880, 540)),
            bounds,
        );
        assert_eq!(no_eff.status, "no_effect");
        assert!(!no_eff.screen_updated);
        assert_eq!(no_eff.nearest_elements.len(), 1);
        assert_eq!(no_eff.nearest_elements[0].label, "Export CSV");
        assert!((no_eff.nearest_elements[0].x_norm - 485).abs() <= 2);

        let unsnapped_ok = build_feedback_from_observation(
            "call_u",
            "click",
            Vec::new(),
            &ExecutionOutcome::Ok {
                detail: "clicked (958, 1058) [raw=(958, 1058) mode=UnsnappedRaw fg=\"\" uia_n=1]".into(),
                elapsed_ms: 2.0,
            },
            Some(&pre),
            true,
            false,
            Some((2880, 540)),
            bounds,
        );
        assert_eq!(unsnapped_ok.status, "ok");
        assert_eq!(unsnapped_ok.nearest_elements.len(), 1);

        let blocked = build_feedback_from_observation(
            "call_1",
            "click",
            Vec::new(),
            &ExecutionOutcome::BlockedElevatedWindow {
                detail: "elevated".into(),
            },
            Some(&pre),
            false,
            false,
            None,
            bounds,
        );
        assert_eq!(blocked.status, "blocked_elevated_window");
        assert!(!blocked.screen_updated);
    }

    #[tokio::test]
    async fn maybe_refine_click_crop_zoom_remaps_non_uia_canvas_targets() {
        use crate::uia::{RefinedCropPoint, RefinerFuture};
        use std::sync::Arc;

        struct MockRefiner;
        impl CropZoomRefiner for MockRefiner {
            fn refine_crop<'a>(
                &'a self,
                crop_png: &'a [u8],
                _target_label: Option<&'a str>,
                _control_type: Option<&'a str>,
            ) -> RefinerFuture<'a, RefinedCropPoint> {
                assert!(crop_png.starts_with(&[0x89, b'P', b'N', b'G']));
                Box::pin(async move {
                    // Bottom-right quadrant of the 320x320 crop -> +80 px offset from center!
                    Ok(RefinedCropPoint {
                        x: 750.0,
                        y: 750.0,
                        confidence: 0.96,
                    })
                })
            }
        }

        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let raw = RawFrame {
            width: 1920,
            height: 1080,
            monitor_bounds: bounds,
            bgra: Arc::new(vec![128u8; 1920 * 1080 * 4]),
            dirty_rects: Vec::new(),
            captured_at: Instant::now(),
            capture_ms: 0.0,
            recovered_access_lost: false,
        };
        let encoder = FrameEncoder::new(1280, 720, 82);
        let uia = UiaIndex::new();
        uia.publish(UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Figma Canvas".into(),
            focused_control: None,
            elements: Vec::new(),
            captured_at: Some(Instant::now()),
            scan_ms: 1.0,
        });

        let click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Layer Node".into()),
            control_type: None,
            button: MouseButton::Left,
            double_click: false,
        };
        let refined = maybe_refine_click_crop_zoom(
            &click,
            bounds,
            Some(&uia),
            Some(&raw),
            &encoder,
            Some(&MockRefiner),
        )
        .await;

        match refined {
            Action::Click { x, y, .. } => {
                let (px, py) = normalized_to_physical(x, y, bounds);
                // Crop centered around (960, 540) spans [800..1120] x [380..700]; 750/1000 is ~1040, 620.
                assert!((px - 1040).abs() <= 2, "expected px near 1040, got {px}");
                assert!((py - 620).abs() <= 2, "expected py near 620, got {py}");
            }
            other => panic!("expected Click, got {other:?}"),
        }
    }

    #[test]
    fn meaningful_visual_change_ignores_tiny_remote_caret_and_detects_roi_or_banner() {
        let roi = RectPx {
            left: 880,
            top: 460,
            right: 1040,
            bottom: 620,
        };

        // No dirty rects -> false.
        assert!(!frame_has_meaningful_visual_change(&[], &roi));

        // Tiny 2x16 blinking caret far outside ROI -> false.
        let remote_caret = RectPx {
            left: 40,
            top: 40,
            right: 42,
            bottom: 56,
        };
        assert!(!frame_has_meaningful_visual_change(&[remote_caret], &roi));

        // 49x50 (2,450 px^2) remote flicker just below threshold -> false.
        let sub_threshold = RectPx {
            left: 10,
            top: 10,
            right: 59,
            bottom: 60,
        };
        assert!(!frame_has_meaningful_visual_change(&[sub_threshold], &roi));

        // Small rect intersecting ROI -> true.
        let roi_hit = RectPx {
            left: 950,
            top: 530,
            right: 958,
            bottom: 538,
        };
        assert!(frame_has_meaningful_visual_change(
            &[remote_caret, roi_hit],
            &roi
        ));

        // 200x40 (8,000 px^2) remote modal/banner outside ROI -> true.
        let remote_banner = RectPx {
            left: 100,
            top: 20,
            right: 300,
            bottom: 60,
        };
        assert!(frame_has_meaningful_visual_change(&[remote_banner], &roi));
    }

    #[test]
    fn executor_risk_countdown_cancels_on_voice_barge_in_with_hud() {
        use crate::overlay::HudOverlayGuard;

        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 640,
            bottom: 360,
        };
        let hud_guard = HudOverlayGuard::start(bounds).expect("start HUD");
        let barge_in = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            enforce_risk_gate: true,
            risk_countdown_ms: 1500,
            ..Config::default()
        };
        let exec = Win32Executor::new(cfg, None)
            .with_hud(hud_guard.handle())
            .with_barge_in(Arc::clone(&barge_in));

        let b_clone = Arc::clone(&barge_in);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            b_clone.store(true, Ordering::Release);
        });

        let delete_click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Delete File".to_string()),
            control_type: Some("Button".to_string()),
            button: MouseButton::Left,
            double_click: false,
        };
        let (outcome, pt) = exec.execute_with_point(&delete_click, bounds, None, false);
        trigger.join().expect("join trigger");

        assert!(pt.is_none());
        match outcome {
            ExecutionOutcome::BlockedByRiskGate { reason } => {
                assert!(
                    reason.contains("cancelled by voice barge-in"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected BlockedByRiskGate, got {other:?}"),
        }
    }
}
