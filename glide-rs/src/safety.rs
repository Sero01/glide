use crate::core::{Action, RectPx, UiElement};
use crate::overlay::{HudHandle, HudPhase};
use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwapOption;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG,
    MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
    WM_MOUSEMOVE, WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
};

/// Global active hook state pointer (wait-free RCU slot; Win32 low-level hooks take no user-data pointer).
static ACTIVE_STATE: ArcSwapOption<KillSwitchState> = ArcSwapOption::const_empty();

struct KillSwitchState {
    tripped: AtomicBool,
    armed: AtomicBool,
    anchor_valid: AtomicBool,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    mouse_takeover_px_sq: i64,
    esc_double_tap_ms: u32,
    last_esc_time_ms: AtomicU32,
    trip_info: Mutex<Option<(String, Instant)>>,
}

impl KillSwitchState {
    fn new(mouse_takeover_px: i32, esc_double_tap_ms: u64) -> Self {
        let px = i64::from(mouse_takeover_px.max(1));
        Self {
            tripped: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            anchor_valid: AtomicBool::new(false),
            anchor_x: AtomicI32::new(0),
            anchor_y: AtomicI32::new(0),
            mouse_takeover_px_sq: px * px,
            esc_double_tap_ms: esc_double_tap_ms.min(u32::MAX as u64) as u32,
            last_esc_time_ms: AtomicU32::new(0),
            trip_info: Mutex::new(None),
        }
    }

    #[inline]
    fn update_anchor(&self, x: i32, y: i32) {
        self.anchor_x.store(x, Ordering::Release);
        self.anchor_y.store(y, Ordering::Release);
        self.anchor_valid.store(true, Ordering::Release);
    }

    #[inline]
    fn on_mouse_event(&self, msg: u32, x: i32, y: i32, is_injected: bool) {
        if !self.armed.load(Ordering::Acquire) || self.tripped.load(Ordering::Acquire) {
            return;
        }
        if is_injected {
            // Re-anchor on our own injected cursor moves so 1 px physical mouse jitter
            // immediately after SendInput does not measure delta from a stale anchor.
            if msg == WM_MOUSEMOVE {
                self.update_anchor(x, y);
            }
            return;
        }
        match msg {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                self.trip("physical mouse click takeover");
            }
            WM_MOUSEMOVE => {
                if !self.anchor_valid.load(Ordering::Acquire) {
                    self.update_anchor(x, y);
                } else {
                    let dx = i64::from(x - self.anchor_x.load(Ordering::Acquire));
                    let dy = i64::from(y - self.anchor_y.load(Ordering::Acquire));
                    if dx * dx + dy * dy > self.mouse_takeover_px_sq {
                        self.trip("physical mouse movement > threshold");
                    }
                }
            }
            _ => {}
        }
    }

    #[inline]
    fn trip(&self, reason: &str) {
        if !self.tripped.swap(true, Ordering::SeqCst) {
            if let Ok(mut guard) = self.trip_info.lock() {
                *guard = Some((reason.to_string(), Instant::now()));
            }
            warn!(reason, "Physical kill switch tripped");
        }
    }
}

/// Handle to the `<5 ms` Win32 `WH_MOUSE_LL` + `WH_KEYBOARD_LL` physical takeover kill switch.
#[derive(Clone)]
pub struct KillSwitch {
    state: Arc<KillSwitchState>,
}

#[allow(dead_code)]
impl KillSwitch {
    pub fn is_tripped(&self) -> bool {
        self.state.tripped.load(Ordering::Acquire)
    }

    pub fn trip_reason(&self) -> Option<String> {
        self.state
            .trip_info
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(r, _)| r.clone()))
    }

    pub fn trip_manually(&self, reason: &str) {
        self.state.trip(reason);
    }

    /// Explicitly update the physical cursor takeover anchor coordinates.
    pub fn reanchor(&self, x: i32, y: i32) {
        self.state.update_anchor(x, y);
    }

    /// Arm mouse-movement takeover detection, anchoring to the current cursor coordinates.
    /// Double-tap `Esc` is always active while the hook thread is running.
    pub fn arm(&self) {
        let mut pt = POINT::default();
        let ok = unsafe { GetCursorPos(&mut pt).is_ok() };
        if ok {
            self.state.update_anchor(pt.x, pt.y);
        } else {
            self.state.anchor_valid.store(false, Ordering::Release);
        }
        self.state.armed.store(true, Ordering::Release);
    }

    /// Disarm physical mouse movement detection (e.g. when idle between runs).
    pub fn disarm(&self) {
        self.state.armed.store(false, Ordering::Release);
    }

    /// Clear a tripped kill switch and re-anchor cursor position.
    pub fn reset(&self) {
        if let Ok(mut g) = self.state.trip_info.lock() {
            *g = None;
        }
        self.state.last_esc_time_ms.store(0, Ordering::Release);
        self.state.tripped.store(false, Ordering::SeqCst);
        if self.state.armed.load(Ordering::Acquire) {
            self.arm();
        }
    }
}

/// Owns the background Win32 hook message-loop thread and unhooks cleanly on drop.
pub struct KillSwitchGuard {
    handle: KillSwitch,
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl KillSwitchGuard {
    /// Start the dedicated `WH_MOUSE_LL` + `WH_KEYBOARD_LL` listener thread.
    pub fn start(mouse_takeover_px: i32, esc_double_tap_ms: u64) -> Result<Self> {
        let state = Arc::new(KillSwitchState::new(mouse_takeover_px, esc_double_tap_ms));
        let prev = ACTIVE_STATE.compare_and_swap(&None::<Arc<KillSwitchState>>, Some(Arc::clone(&state)));
        if prev.is_some() {
            return Err(anyhow!("KillSwitchGuard is already active in this process"));
        }

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<u32>>(1);

        let join_handle = thread::Builder::new()
            .name("glide-killswitch".to_string())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };
                let mouse_hook = unsafe {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), HINSTANCE::default(), 0)
                };
                let kbd_hook = unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(low_level_keyboard_proc),
                        HINSTANCE::default(),
                        0,
                    )
                };

                let (mouse_hook, kbd_hook) = match (mouse_hook, kbd_hook) {
                    (Ok(mh), Ok(kh)) => {
                        let _ = tx.send(Ok(tid));
                        (mh, kh)
                    }
                    (mh, kh) => {
                        if let Ok(h) = mh {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        if let Ok(h) = kh {
                            unsafe {
                                let _ = UnhookWindowsHookEx(h);
                            }
                        }
                        let _ = tx.send(Err(anyhow!(
                            "Failed to install WH_MOUSE_LL / WH_KEYBOARD_LL hooks"
                        )));
                        return;
                    }
                };

                info!(tid, "WH_MOUSE_LL and WH_KEYBOARD_LL kill-switch hooks installed");

                let mut msg = MSG::default();
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(mouse_hook);
                    let _ = UnhookWindowsHookEx(kbd_hook);
                }
                info!(tid, "Kill-switch hook thread exited cleanly");
            })
            .context("spawn kill-switch hook thread")?;

        let thread_id = match rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(e)) => {
                ACTIVE_STATE.store(None);
                return Err(e);
            }
            Err(_) => {
                ACTIVE_STATE.store(None);
                return Err(anyhow!("Kill-switch hook thread terminated before reporting ready"));
            }
        };

        Ok(Self {
            handle: KillSwitch { state },
            thread_id,
            join_handle: Some(join_handle),
        })
    }

    pub fn handle(&self) -> KillSwitch {
        self.handle.clone()
    }
}

impl Drop for KillSwitchGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
        ACTIVE_STATE.store(None);
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let is_injected = (info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0;
        let msg = wparam.0 as u32;
        let slot = ACTIVE_STATE.load();
        if let Some(state) = slot.as_ref() {
            state.on_mouse_event(msg, info.pt.x, info.pt.y, is_injected);
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        // Ignore software-injected keystrokes.
        let is_injected =
            (info.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0)) != 0;
        if !is_injected {
            let msg = wparam.0 as u32;
            if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN)
                && info.vkCode == u32::from(VK_ESCAPE.0)
            {
                let slot = ACTIVE_STATE.load();
                if let Some(state) = slot.as_ref() {
                    let now_ms = info.time.max(1);
                    let prev_ms = state.last_esc_time_ms.swap(now_ms, Ordering::AcqRel);
                    if prev_ms != 0 && now_ms.wrapping_sub(prev_ms) <= state.esc_double_tap_ms {
                        state.trip("physical double-tap Esc");
                    }
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Risk verdict produced by the `0 ms` Local Risk Gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskVerdict {
    Allow,
    ConfirmRequired { reason: String },
}

const HIGH_IMPACT_VERBS: &[&str] = &[
    "send",
    "delete",
    "remove",
    "purchase",
    "pay",
    "submit order",
    "confirm",
    "format",
    "erase",
];

/// Pure `0 ms` local risk assessment for clicks and destructive hotkeys.
pub fn assess_risk(action: &Action, target_uia: Option<&UiElement>) -> RiskVerdict {
    match action {
        Action::Click { target_label, .. } => {
            if let Some(label) = target_label {
                if let Some(verb) = matched_high_impact_verb(label) {
                    return RiskVerdict::ConfirmRequired {
                        reason: format!("click target '{label}' matched high-impact verb '{verb}'"),
                    };
                }
            }
            if let Some(el) = target_uia {
                if let Some(verb) = matched_high_impact_verb(&el.name) {
                    return RiskVerdict::ConfirmRequired {
                        reason: format!(
                            "UIA element '{}' matched high-impact verb '{verb}'",
                            el.name
                        ),
                    };
                }
            }
            RiskVerdict::Allow
        }
        Action::KeyChord { keys } => {
            let norm: Vec<String> = keys.iter().map(|k| k.trim().to_ascii_lowercase()).collect();
            let has_shift = norm.iter().any(|k| k == "shift");
            let has_alt = norm.iter().any(|k| k == "alt");
            let has_del = norm.iter().any(|k| k == "delete" || k == "del");
            let has_f4 = norm.iter().any(|k| k == "f4");

            if has_shift && has_del {
                return RiskVerdict::ConfirmRequired {
                    reason: "destructive hotkey Shift+Delete".to_string(),
                };
            }
            if has_alt && has_f4 {
                return RiskVerdict::ConfirmRequired {
                    reason: "destructive hotkey Alt+F4".to_string(),
                };
            }
            RiskVerdict::Allow
        }
        _ => RiskVerdict::Allow,
    }
}

fn matched_high_impact_verb(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    for &verb in HIGH_IMPACT_VERBS {
        if verb.contains(' ') {
            if lower.contains(verb) {
                return Some(verb);
            }
        } else if lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word == verb)
        {
            return Some(verb);
        }
    }
    None
}

/// Outcome of the 2-second cancelable Local Risk Gate countdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskCountdownOutcome {
    Approved,
    CancelledByKillSwitch { reason: String },
    CancelledByVoiceBargeIn,
    CancelledByUser,
}

/// Run a cancelable visual risk countdown (e.g., `2.0 s`) on the HUD overlay.
///
/// Safety rule: if `hud` is `None`, never auto-approve invisibly — return `CancelledByKillSwitch`.
/// Polls `kill_switch`, `barge_in`, and `cancel_flag` in `40 ms` slices so any Stop click,
/// physical takeover, or spoken interruption cancels the high-impact action immediately before `SendInput`.
#[allow(clippy::too_many_arguments)]
pub fn run_cancelable_risk_countdown(
    duration: Duration,
    reason: &str,
    target_box: Option<RectPx>,
    target_label: Option<&str>,
    hud: Option<&HudHandle>,
    kill_switch: Option<&KillSwitch>,
    barge_in: Option<&AtomicBool>,
    cancel_flag: Option<&AtomicBool>,
) -> RiskCountdownOutcome {
    let Some(hud_handle) = hud else {
        return RiskCountdownOutcome::CancelledByKillSwitch {
            reason: format!("no visible HUD for risk countdown: {reason}"),
        };
    };

    let total_secs = duration.as_secs_f32().max(0.1);
    let deadline = Instant::now() + duration;

    loop {
        if let Some(ks) = kill_switch {
            if ks.is_tripped() {
                let ks_reason = ks
                    .trip_reason()
                    .unwrap_or_else(|| "physical kill switch tripped during risk countdown".to_string());
                hud_handle.set_status(HudPhase::PausedKillSwitch, format!("Paused: {ks_reason}"));
                return RiskCountdownOutcome::CancelledByKillSwitch { reason: ks_reason };
            }
        }
        if cancel_flag.is_some_and(|c| c.load(Ordering::Acquire)) {
            hud_handle.set_status(HudPhase::Idle, "Cancelled");
            return RiskCountdownOutcome::CancelledByUser;
        }
        if barge_in.is_some_and(|b| b.load(Ordering::Acquire)) {
            hud_handle.set_status(HudPhase::Listening, "Cancelled by voice barge-in");
            return RiskCountdownOutcome::CancelledByVoiceBargeIn;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let rem_secs = remaining.as_secs_f32();
        hud_handle.set_risk_countdown_with_label(
            reason,
            rem_secs,
            total_secs,
            target_box,
            target_label,
        );

        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(40)));
    }

    hud_handle.set_status(
        HudPhase::Acting,
        format!("Approved: {}", target_label.unwrap_or("High-impact action")),
    );
    RiskCountdownOutcome::Approved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::MouseButton;

    #[test]
    fn risk_gate_flags_destructive_verbs_and_hotkeys() {
        let send_click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Send Email".to_string()),
            control_type: Some("Button".to_string()),
            button: MouseButton::Left,
            double_click: false,
        };
        assert!(matches!(
            assess_risk(&send_click, None),
            RiskVerdict::ConfirmRequired { .. }
        ));

        let safe_click = Action::Click {
            x: 500.0,
            y: 500.0,
            target_label: Some("Export CSV".to_string()),
            control_type: Some("Button".to_string()),
            button: MouseButton::Left,
            double_click: false,
        };
        assert_eq!(assess_risk(&safe_click, None), RiskVerdict::Allow);

        // Word-boundary check: "Pay" must not falsely trigger on "Replay".
        let replay_click = Action::Click {
            x: 100.0,
            y: 100.0,
            target_label: Some("Replay Video".to_string()),
            control_type: None,
            button: MouseButton::Left,
            double_click: false,
        };
        assert_eq!(assess_risk(&replay_click, None), RiskVerdict::Allow);

        let alt_f4 = Action::KeyChord {
            keys: vec!["Alt".into(), "F4".into()],
        };
        assert!(matches!(
            assess_risk(&alt_f4, None),
            RiskVerdict::ConfirmRequired { .. }
        ));

        let shift_del = Action::KeyChord {
            keys: vec!["shift".into(), "delete".into()],
        };
        assert!(matches!(
            assess_risk(&shift_del, None),
            RiskVerdict::ConfirmRequired { .. }
        ));
    }

    #[test]
    fn kill_switch_state_trips_and_resets() {
        let st = Arc::new(KillSwitchState::new(30, 400));
        let ks = KillSwitch { state: st };
        assert!(!ks.is_tripped());
        ks.trip_manually("test");
        assert!(ks.is_tripped());
        assert_eq!(ks.trip_reason().as_deref(), Some("test"));
        ks.reset();
        assert!(!ks.is_tripped());
        assert!(ks.trip_reason().is_none());
    }

    #[test]
    fn injected_move_reanchors_preventing_false_jitter_trip() {
        let st = Arc::new(KillSwitchState::new(30, 400));
        let ks = KillSwitch {
            state: Arc::clone(&st),
        };
        st.update_anchor(100, 100);
        st.armed.store(true, Ordering::Release);

        // Software-injected move to (1026, 413) re-anchors without tripping.
        st.on_mouse_event(WM_MOUSEMOVE, 1026, 413, true);
        assert!(!ks.is_tripped());

        // ~11.4 px physical jitter around the re-anchored position must NOT trip.
        st.on_mouse_event(WM_MOUSEMOVE, 1035, 420, false);
        assert!(!ks.is_tripped());

        // Physical move 44 px > 30 px threshold from (1026, 413) MUST trip.
        st.on_mouse_event(WM_MOUSEMOVE, 1070, 413, false);
        assert!(ks.is_tripped());
    }

    #[test]
    fn risk_countdown_requires_visible_hud_and_cancels_on_kill_switch_or_barge_in() {
        use crate::overlay::HudOverlayGuard;

        // Without a visible HUD, countdown must never silently auto-approve.
        let headless = run_cancelable_risk_countdown(
            Duration::from_secs(2),
            "headless test",
            None,
            Some("Delete"),
            None,
            None,
            None,
            None,
        );
        assert!(matches!(
            headless,
            RiskCountdownOutcome::CancelledByKillSwitch { .. }
        ));

        let hud_guard = HudOverlayGuard::start(RectPx {
            left: 0,
            top: 0,
            right: 480,
            bottom: 240,
        })
        .expect("start HUD for risk countdown test");
        let hud = hud_guard.handle();
        let st = Arc::new(KillSwitchState::new(30, 400));
        let ks = KillSwitch { state: st };
        let barge_in = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let target_box = Some(RectPx {
            left: 40,
            top: 40,
            right: 160,
            bottom: 80,
        });

        // 1) Kill-switch trip mid-countdown cancels immediately.
        let ks_clone = ks.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(70));
            ks_clone.trip_manually("physical Esc double-tap");
        });
        let started = Instant::now();
        let out_ks = run_cancelable_risk_countdown(
            Duration::from_secs(2),
            "click target 'Delete' matched high-impact verb 'delete'",
            target_box,
            Some("Delete"),
            Some(&hud),
            Some(&ks),
            Some(&barge_in),
            Some(&cancel_flag),
        );
        stopper.join().expect("join ks stopper");
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "kill-switch cancellation took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(
            out_ks,
            RiskCountdownOutcome::CancelledByKillSwitch {
                reason: "physical Esc double-tap".to_string()
            }
        );
        assert_eq!(hud.current_state().phase, HudPhase::PausedKillSwitch);

        // 2) Voice barge-in mid-countdown cancels immediately.
        ks.reset();
        let barge_clone = Arc::clone(&barge_in);
        let speaker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(70));
            barge_clone.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let out_barge = run_cancelable_risk_countdown(
            Duration::from_secs(2),
            "destructive hotkey Shift+Delete",
            target_box,
            Some("shift+delete"),
            Some(&hud),
            Some(&ks),
            Some(&barge_in),
            Some(&cancel_flag),
        );
        speaker.join().expect("join barge stopper");
        assert!(started.elapsed() < Duration::from_millis(600));
        assert_eq!(out_barge, RiskCountdownOutcome::CancelledByVoiceBargeIn);
        assert_eq!(hud.current_state().phase, HudPhase::Listening);

        // 3) Harness Stop/Cancel button mid-countdown cancels immediately.
        barge_in.store(false, Ordering::Release);
        let cancel_clone = Arc::clone(&cancel_flag);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(70));
            cancel_clone.store(true, Ordering::Release);
        });
        let out_cancel = run_cancelable_risk_countdown(
            Duration::from_secs(2),
            "click target 'Delete' matched high-impact verb 'delete'",
            target_box,
            Some("Delete"),
            Some(&hud),
            Some(&ks),
            Some(&barge_in),
            Some(&cancel_flag),
        );
        canceller.join().expect("join canceller");
        assert_eq!(out_cancel, RiskCountdownOutcome::CancelledByUser);

        // 4) Uninterrupted countdown completes cleanly and approves.
        cancel_flag.store(false, Ordering::Release);
        let out_ok = run_cancelable_risk_countdown(
            Duration::from_millis(120),
            "click target 'Confirm' matched high-impact verb 'confirm'",
            target_box,
            Some("Confirm"),
            Some(&hud),
            Some(&ks),
            Some(&barge_in),
            Some(&cancel_flag),
        );
        assert_eq!(out_ok, RiskCountdownOutcome::Approved);
    }
}
