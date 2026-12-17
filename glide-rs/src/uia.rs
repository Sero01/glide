#![allow(dead_code)]
//! Phase 2: Dedicated COM STA UI Automation worker publishing lock-free
//! `ArcSwap<UiaSnapshot>` foreground control trees, hard `15 ms` click-time
//! lookup guard, guarded semantic magnetic snap, and Layer 2 crop-zoom refiner.

use crate::core::{encode_base64, resolve_creds_api_key, RectPx, UiElement, UiaSnapshot};
use anyhow::{anyhow, Context, Result};
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::core::w;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCondition,
    TreeScope_Descendants, UIA_AppBarControlTypeId, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
    UIA_CalendarControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_CustomControlTypeId, UIA_DataGridControlTypeId,
    UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_GroupControlTypeId, UIA_HeaderControlTypeId, UIA_HeaderItemControlTypeId,
    UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    UIA_NamePropertyId, UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId, UIA_SemanticZoomControlTypeId,
    UIA_SeparatorControlTypeId, UIA_SliderControlTypeId, UIA_SpinnerControlTypeId,
    UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TableControlTypeId, UIA_TextControlTypeId,
    UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId, UIA_ToolBarControlTypeId,
    UIA_ToolTipControlTypeId, UIA_TreeControlTypeId, UIA_TreeItemControlTypeId,
    UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowExW, FindWindowW, GetForegroundWindow, GetWindowTextW,
    PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
};

pub const SNAP_RADIUS_PX: i32 = 48;
pub const MIN_SNAP_SIMILARITY: f32 = 0.55;
pub const GLOBAL_LABEL_FALLBACK_SIMILARITY: f32 = 0.85;

const MAX_ELEMENTS_PER_SCAN: i32 = 600;
const SCREEN_1080P_QUARTER_AREA: i64 = (1920 * 1080) / 4;
const NO_UIA_DENSITY_RADIUS_PX: f32 = 96.0;
const FLASH_LITE_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash-lite:generateContent";
const FLASH_LITE_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Default)]
struct UiaSyncState {
    generation: u64,
    refresh_requested: bool,
    shutdown: bool,
}

struct UiaShared {
    snapshot: ArcSwap<UiaSnapshot>,
    sync: (Mutex<UiaSyncState>, Condvar),
    worker_alive: AtomicBool,
}

impl Default for UiaShared {
    fn default() -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(UiaSnapshot::default()),
            sync: (Mutex::new(UiaSyncState::default()), Condvar::new()),
            worker_alive: AtomicBool::new(false),
        }
    }
}

/// Lock-free foreground UIA snapshot handle populated by the background COM STA worker.
#[derive(Clone, Default)]
pub struct UiaIndex {
    shared: Arc<UiaShared>,
}

impl UiaIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wait-free load of the latest foreground UIA snapshot.
    pub fn latest(&self) -> Arc<UiaSnapshot> {
        self.shared.snapshot.load_full()
    }

    /// Publish a snapshot and advance the generation counter (useful in tests and by the STA worker).
    pub fn publish(&self, next: UiaSnapshot) {
        self.shared.snapshot.store(Arc::new(next));
        let (lock, cvar) = &self.shared.sync;
        if let Ok(mut st) = lock.lock() {
            st.generation = st.generation.wrapping_add(1);
            cvar.notify_all();
        }
    }

    /// Wake the background STA worker to perform an immediate foreground UIA scan.
    pub fn request_refresh(&self) {
        let (lock, cvar) = &self.shared.sync;
        if let Ok(mut st) = lock.lock() {
            st.refresh_requested = true;
            cvar.notify_all();
        }
    }

    /// Return a fresh snapshot matching the current foreground window if within `max_age`.
    /// Otherwise request an immediate refresh and wait at most `timeout` (`15 ms` at click time)
    /// so hung COM/Electron providers never stall `SendInput`.
    pub fn fresh_snapshot(&self, max_age: Duration, timeout: Duration) -> Arc<UiaSnapshot> {
        let current = self.latest();
        if !self.shared.worker_alive.load(Ordering::Acquire) {
            return current;
        }

        let fg_hwnd = unsafe { GetForegroundWindow() }.0 as isize;
        let is_fresh = current.foreground_hwnd == fg_hwnd
            && current
                .captured_at
                .is_some_and(|ts| ts.elapsed() <= max_age);
        if is_fresh {
            return current;
        }

        if timeout.is_zero() {
            self.request_refresh();
            return current;
        }

        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &self.shared.sync;
        if let Ok(mut st) = lock.lock() {
            let mut seen_gen = st.generation;
            st.refresh_requested = true;
            cvar.notify_all();

            while !st.shutdown && self.shared.worker_alive.load(Ordering::Acquire) {
                if st.generation != seen_gen {
                    let candidate = self.latest();
                    if candidate.foreground_hwnd == fg_hwnd {
                        return candidate;
                    }
                    seen_gen = st.generation;
                    st.refresh_requested = true;
                    cvar.notify_all();
                }

                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (next_st, wait_res) = match cvar.wait_timeout(st, rem) {
                    Ok(pair) => pair,
                    Err(poisoned) => poisoned.into_inner(),
                };
                st = next_st;
                if wait_res.timed_out() {
                    break;
                }
            }
        }

        self.latest()
    }
}

struct ComStaGuard {
    initialized: bool,
}

impl ComStaGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self { initialized: true })
        } else {
            Err(anyhow!(
                "CoInitializeEx(COINIT_APARTMENTTHREADED) failed: {hr:?}"
            ))
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Owns the dedicated `"glide-uia-sta"` COM STA worker thread and shuts it down cleanly on drop.
pub struct UiaWorkerGuard {
    index: UiaIndex,
    join_handle: Option<JoinHandle<()>>,
}

impl UiaWorkerGuard {
    pub fn start() -> Result<Self> {
        let index = UiaIndex::new();
        let worker_index = index.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let join_handle = thread::Builder::new()
            .name("glide-uia-sta".to_string())
            .spawn(move || run_sta_worker(worker_index, tx))
            .context("spawn glide-uia-sta worker thread")?;

        match rx.recv() {
            Ok(Ok(())) => Ok(Self {
                index,
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(anyhow!("UIA STA worker thread terminated before signaling ready"))
            }
        }
    }

    pub fn index(&self) -> UiaIndex {
        self.index.clone()
    }
}

impl Drop for UiaWorkerGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &self.index.shared.sync;
            if let Ok(mut st) = lock.lock() {
                st.shutdown = true;
                cvar.notify_all();
            }
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

fn drain_sta_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn run_sta_worker(index: UiaIndex, ready_tx: std::sync::mpsc::SyncSender<Result<()>>) {
    let _com_guard = match ComStaGuard::init() {
        Ok(g) => g,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let automation: IUIAutomation =
        match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
            Ok(a) => a,
            Err(err) => {
                let _ = ready_tx.send(Err(err).context("CoCreateInstance(CUIAutomation)"));
                return;
            }
        };

    let cache_req = match build_cache_request(&automation) {
        Ok(req) => req,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let control_view_cond = match unsafe { automation.ControlViewCondition() } {
        Ok(cond) => cond,
        Err(err) => {
            let _ = ready_tx.send(Err(err).context("IUIAutomation::ControlViewCondition"));
            return;
        }
    };

    index.shared.worker_alive.store(true, Ordering::Release);
    let _ = ready_tx.send(Ok(()));
    info!("UIA COM STA worker started (adaptive 120-1000 ms poll + on-demand refresh)");

    loop {
        drain_sta_messages();
        let snap = scan_foreground(&automation, &cache_req, &control_view_cond);
        let poll_wait =
            Duration::from_millis((snap.scan_ms * 1.5).round().clamp(120.0, 1000.0) as u64);
        index.publish(snap);
        drain_sta_messages();

        let (lock, cvar) = &index.shared.sync;
        let mut st = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if st.shutdown {
            break;
        }
        if !st.refresh_requested {
            let (next_st, _) = match cvar.wait_timeout(st, poll_wait) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            st = next_st;
        }
        if st.shutdown {
            break;
        }
        st.refresh_requested = false;
    }

    index.shared.worker_alive.store(false, Ordering::Release);
    let (lock, cvar) = &index.shared.sync;
    if let Ok(mut st) = lock.lock() {
        st.shutdown = true;
        cvar.notify_all();
    }
    info!("UIA COM STA worker exited cleanly");
}

fn build_cache_request(automation: &IUIAutomation) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let req = automation
            .CreateCacheRequest()
            .context("IUIAutomation::CreateCacheRequest")?;
        for prop in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_AutomationIdPropertyId,
        ] {
            req.AddProperty(prop)
                .with_context(|| format!("AddProperty({})", prop.0))?;
        }
        Ok(req)
    }
}

fn read_window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

fn append_hwnd_elements(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    control_view_cond: &IUIAutomationCondition,
    hwnd: HWND,
    max_elements: i32,
    elements: &mut Vec<UiElement>,
) {
    if hwnd.0.is_null() {
        return;
    }
    match unsafe { automation.ElementFromHandleBuildCache(hwnd, cache_req) } {
        Ok(root) => {
            match unsafe {
                root.FindAllBuildCache(TreeScope_Descendants, control_view_cond, cache_req)
            } {
                Ok(arr) => {
                    let count = unsafe { arr.Length().unwrap_or(0) }
                        .max(0)
                        .min(max_elements);
                    elements.reserve(count as usize);
                    for idx in 0..count {
                        let Ok(el) = (unsafe { arr.GetElement(idx) }) else {
                            continue;
                        };
                        let is_enabled = unsafe { el.CachedIsEnabled() }
                            .map(|b| b.as_bool())
                            .unwrap_or(false);
                        let is_offscreen = unsafe { el.CachedIsOffscreen() }
                            .map(|b| b.as_bool())
                            .unwrap_or(true);
                        if !is_enabled || is_offscreen {
                            continue;
                        }

                        let Ok(rect) = (unsafe { el.CachedBoundingRectangle() }) else {
                            continue;
                        };
                        let w64 = i64::from(rect.right) - i64::from(rect.left);
                        let h64 = i64::from(rect.bottom) - i64::from(rect.top);
                        if !(4..=16384).contains(&w64) || !(4..=16384).contains(&h64) {
                            continue;
                        }
                        let bounds = RectPx {
                            left: rect.left,
                            top: rect.top,
                            right: rect.right,
                            bottom: rect.bottom,
                        };

                        let ct_id = unsafe { el.CachedControlType() }
                            .unwrap_or(UIA_CONTROLTYPE_ID(0));
                        let control_type = control_type_name(ct_id);
                        let name = unsafe { el.CachedName() }
                            .map(|b| b.to_string().trim().to_string())
                            .unwrap_or_default();
                        let automation_id = unsafe { el.CachedAutomationId() }
                            .map(|b| b.to_string().trim().to_string())
                            .unwrap_or_default();

                        if !should_keep_element(control_type, &name, &bounds) {
                            continue;
                        }

                        elements.push(UiElement {
                            name,
                            control_type: control_type.to_string(),
                            automation_id,
                            bounds,
                            is_enabled,
                            is_offscreen,
                        });
                    }
                }
                Err(err) => {
                    debug!(error = ?err, hwnd = ?hwnd.0, "FindAllBuildCache failed for window");
                }
            }
        }
        Err(err) => {
            debug!(error = ?err, hwnd = ?hwnd.0, "ElementFromHandleBuildCache failed for window");
        }
    }
}

fn scan_foreground(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    control_view_cond: &IUIAutomationCondition,
) -> UiaSnapshot {
    let t0 = Instant::now();
    let fg_hwnd = unsafe { GetForegroundWindow() };

    let (foreground_hwnd, foreground_title, focused_control) = if fg_hwnd.0.is_null() {
        (0, String::new(), None)
    } else {
        let title = read_window_title(fg_hwnd);
        let focused = unsafe { automation.GetFocusedElementBuildCache(cache_req) }
            .ok()
            .and_then(|el| {
                let name = unsafe { el.CachedName() }
                    .ok()
                    .map(|b| b.to_string().trim().to_string())
                    .unwrap_or_default();
                let ct = unsafe { el.CachedControlType() }
                    .ok()
                    .map(control_type_name)
                    .unwrap_or("Unknown");
                match (name.is_empty(), ct == "Unknown") {
                    (true, true) => None,
                    (true, false) => Some(ct.to_string()),
                    (false, true) => Some(name),
                    (false, false) => Some(format!("{ct}: {name}")),
                }
            });
        (fg_hwnd.0 as isize, title, focused)
    };

    let mut elements = Vec::new();
    if !fg_hwnd.0.is_null() {
        append_hwnd_elements(
            automation,
            cache_req,
            control_view_cond,
            fg_hwnd,
            MAX_ELEMENTS_PER_SCAN,
            &mut elements,
        );
    }

    // Always merge the Windows primary and secondary taskbars (~20 controls, <2 ms)
    // so Start and pinned/running taskbar icons snap accurately even when another window is focused.
    let primary_tray = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }
        .ok()
        .filter(|h| !h.0.is_null());
    if let Some(tray) = primary_tray {
        if tray != fg_hwnd {
            append_hwnd_elements(
                automation,
                cache_req,
                control_view_cond,
                tray,
                128,
                &mut elements,
            );
        }
    }

    let mut prev_sec = HWND::default();
    for _ in 0..8 {
        let next_sec = unsafe {
            FindWindowExW(
                HWND::default(),
                prev_sec,
                w!("Shell_SecondaryTrayWnd"),
                None,
            )
        };
        let Ok(sec) = next_sec else {
            break;
        };
        if sec.0.is_null() || prev_sec == sec {
            break;
        }
        if sec != fg_hwnd && Some(sec) != primary_tray {
            append_hwnd_elements(
                automation,
                cache_req,
                control_view_cond,
                sec,
                128,
                &mut elements,
            );
        }
        prev_sec = sec;
    }

    UiaSnapshot {
        foreground_hwnd,
        foreground_title,
        focused_control,
        elements,
        captured_at: Some(Instant::now()),
        scan_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

fn should_keep_element(control_type: &str, name: &str, bounds: &RectPx) -> bool {
    match control_type {
        "Button" | "Edit" | "MenuItem" | "TabItem" | "Hyperlink" | "ListItem" | "ComboBox"
        | "CheckBox" | "RadioButton" | "TreeItem" | "DataItem" | "SplitButton" => true,
        "Custom" | "Text" => !name.is_empty() && bounds.area() < SCREEN_1080P_QUARTER_AREA,
        _ => false,
    }
}

fn is_interactive_for_density(el: &UiElement) -> bool {
    el.is_enabled && !el.is_offscreen && should_keep_element(&el.control_type, &el.name, &el.bounds)
}

#[allow(non_upper_case_globals)]
fn control_type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id {
        UIA_ButtonControlTypeId => "Button",
        UIA_CalendarControlTypeId => "Calendar",
        UIA_CheckBoxControlTypeId => "CheckBox",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_EditControlTypeId => "Edit",
        UIA_HyperlinkControlTypeId => "Hyperlink",
        UIA_ImageControlTypeId => "Image",
        UIA_ListItemControlTypeId => "ListItem",
        UIA_ListControlTypeId => "List",
        UIA_MenuControlTypeId => "Menu",
        UIA_MenuBarControlTypeId => "MenuBar",
        UIA_MenuItemControlTypeId => "MenuItem",
        UIA_ProgressBarControlTypeId => "ProgressBar",
        UIA_RadioButtonControlTypeId => "RadioButton",
        UIA_ScrollBarControlTypeId => "ScrollBar",
        UIA_SliderControlTypeId => "Slider",
        UIA_SpinnerControlTypeId => "Spinner",
        UIA_StatusBarControlTypeId => "StatusBar",
        UIA_TabControlTypeId => "Tab",
        UIA_TabItemControlTypeId => "TabItem",
        UIA_TextControlTypeId => "Text",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_ToolTipControlTypeId => "ToolTip",
        UIA_TreeControlTypeId => "Tree",
        UIA_TreeItemControlTypeId => "TreeItem",
        UIA_CustomControlTypeId => "Custom",
        UIA_GroupControlTypeId => "Group",
        UIA_ThumbControlTypeId => "Thumb",
        UIA_DataGridControlTypeId => "DataGrid",
        UIA_DataItemControlTypeId => "DataItem",
        UIA_DocumentControlTypeId => "Document",
        UIA_SplitButtonControlTypeId => "SplitButton",
        UIA_WindowControlTypeId => "Window",
        UIA_PaneControlTypeId => "Pane",
        UIA_HeaderControlTypeId => "Header",
        UIA_HeaderItemControlTypeId => "HeaderItem",
        UIA_TableControlTypeId => "Table",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_SeparatorControlTypeId => "Separator",
        UIA_SemanticZoomControlTypeId => "SemanticZoom",
        UIA_AppBarControlTypeId => "AppBar",
        _ => "Unknown",
    }
}

/// Strategy chosen by [`resolve_click_target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapMode {
    DirectInsideHit,
    LocalMagnetic,
    GlobalUiaLabel,
    UnsnappedRaw,
    NeedsCropZoom,
}

/// Diagnostic metadata for the strongest near-miss UIA candidate when snap falls back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapCandidateDebug {
    pub name: String,
    pub control_type: String,
    pub bounds: RectPx,
    pub similarity: f32,
    pub distance_px: f32,
}

/// Output of Guarded Semantic Magnetic Snap for a candidate desktop click coordinate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapResolution {
    pub raw_px: (i32, i32),
    pub final_px: (i32, i32),
    pub mode: SnapMode,
    pub matched_element: Option<UiElement>,
    pub similarity: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_candidate: Option<SnapCandidateDebug>,
}

fn tokenize_alnum_lower(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn strip_taskbar_state_tokens(tokens: &[String]) -> Vec<String> {
    let mut end = tokens.len();
    while end > 1 {
        if end >= 2 && tokens[end - 1] == "pinned" {
            end -= 1;
            continue;
        }
        if end >= 3
            && tokens[end - 2] == "running"
            && matches!(tokens[end - 1].as_str(), "window" | "windows")
        {
            end -= 2;
            if end >= 2 && tokens[end - 1].chars().all(|c| c.is_ascii_digit()) {
                end -= 1;
            }
            continue;
        }
        break;
    }
    tokens[..end].to_vec()
}

fn strip_query_control_and_state_tokens(tokens: &[String]) -> Vec<String> {
    let mut end = strip_taskbar_state_tokens(tokens).len();
    while end > 1 {
        if end >= 2 && tokens[end - 1] == "pinned" {
            end -= 1;
            continue;
        }
        if end >= 3
            && tokens[end - 2] == "running"
            && matches!(tokens[end - 1].as_str(), "window" | "windows")
        {
            end -= 2;
            if end >= 2 && tokens[end - 1].chars().all(|c| c.is_ascii_digit()) {
                end -= 1;
            }
            continue;
        }
        if end >= 3 && tokens[end - 2] == "menu" && tokens[end - 1] == "item" {
            end -= 2;
            continue;
        }
        if end >= 2
            && matches!(
                tokens[end - 1].as_str(),
                "button" | "btn" | "tab" | "link" | "checkbox" | "field" | "input" | "icon"
            )
        {
            end -= 1;
            continue;
        }
        break;
    }
    tokens[..end].to_vec()
}

fn extract_appid_aliases(automation_id: &str) -> Vec<String> {
    let trimmed = automation_id.trim();
    if trimmed.len() <= 6 || !trimmed[..6].eq_ignore_ascii_case("appid:") {
        return Vec::new();
    }
    let after_prefix = trimmed[6..].trim();
    let without_uwp = after_prefix.split('!').next().unwrap_or(after_prefix).trim();
    let cleaned = if without_uwp.len() > 4
        && without_uwp[without_uwp.len() - 4..].eq_ignore_ascii_case(".exe")
    {
        &without_uwp[..without_uwp.len() - 4]
    } else {
        without_uwp
    };
    if cleaned.is_empty() {
        return Vec::new();
    }

    let mut aliases = Vec::new();
    aliases.push(cleaned.to_string());
    if let Some(last) = cleaned.rsplit(['\\', '.']).next() {
        let last_trim = last.trim();
        let is_numeric_only = !last_trim.is_empty() && last_trim.chars().all(|c| c.is_ascii_digit());
        if !last_trim.is_empty() && !is_numeric_only && last_trim != cleaned {
            aliases.push(last_trim.to_string());
        }
    }
    aliases
}

fn char_bigram_dice(a: &str, b: &str) -> f32 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.len() < 2 || bc.len() < 2 {
        return if a == b { 1.0 } else { 0.0 };
    }

    let mut ab: Vec<(char, char)> = ac.windows(2).map(|w| (w[0], w[1])).collect();
    let mut bb: Vec<(char, char)> = bc.windows(2).map(|w| (w[0], w[1])).collect();
    ab.sort_unstable();
    bb.sort_unstable();

    let (mut i, mut j, mut matches) = (0usize, 0usize, 0usize);
    while i < ab.len() && j < bb.len() {
        match ab[i].cmp(&bb[j]) {
            std::cmp::Ordering::Equal => {
                matches += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }

    (2.0 * matches as f32) / ((ab.len() + bb.len()) as f32)
}

fn normalized_levenshtein(a: &str, b: &str) -> f32 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let max_len = ac.len().max(bc.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0usize; bc.len() + 1];

    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    1.0 - (prev[bc.len()] as f32) / (max_len as f32)
}

fn whole_word_subset_score(a: &str, b: &str) -> f32 {
    let wa: Vec<&str> = a.split(' ').filter(|w| !w.is_empty()).collect();
    let wb: Vec<&str> = b.split(' ').filter(|w| !w.is_empty()).collect();
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let a_in_b = wa.iter().all(|w| wb.contains(w));
    let b_in_a = wb.iter().all(|w| wa.contains(w));
    if !a_in_b && !b_in_a {
        return 0.0;
    }
    let shorter_len = a.chars().count().min(b.chars().count()) as f32;
    let longer_len = a.chars().count().max(b.chars().count()).max(1) as f32;
    0.78 * (shorter_len / longer_len).sqrt()
}

fn normalized_pair_similarity(a: &str, b: &str) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let dice = char_bigram_dice(a, b);
    let lev = normalized_levenshtein(a, b);
    let subset = whole_word_subset_score(a, b);
    (0.5 * dice + 0.5 * lev).max(subset).clamp(0.0, 1.0)
}

/// Compute `[0.0..=1.0]` normalized semantic label similarity combining character-bigram Dice,
/// normalized Levenshtein, and whole-word subset containment (testing both raw and UI-state-stripped tokens).
pub fn label_similarity(query: &str, candidate: &str) -> f32 {
    let q_tokens = tokenize_alnum_lower(query);
    let c_tokens = tokenize_alnum_lower(candidate);
    if q_tokens.is_empty() || c_tokens.is_empty() {
        return 0.0;
    }
    let q_raw = q_tokens.join(" ");
    let q_stripped = strip_query_control_and_state_tokens(&q_tokens).join(" ");
    let c_raw = c_tokens.join(" ");
    // Strip only Windows taskbar state suffixes from UIA candidates so meaningful words
    // such as "Close Tab" remain distinct from "Close".
    let c_stripped = strip_taskbar_state_tokens(&c_tokens).join(" ");

    normalized_pair_similarity(&q_raw, &c_raw)
        .max(normalized_pair_similarity(&q_stripped, &c_raw))
        .max(normalized_pair_similarity(&q_raw, &c_stripped))
        .max(normalized_pair_similarity(&q_stripped, &c_stripped))
}

/// Score `el` against `target_label` and optional `target_control_type`, applying `+0.04` for
/// matching `control_type` and `-0.08` for mismatching non-`Custom` `control_type`.
pub fn semantic_match_score(
    target_label: &str,
    target_control_type: Option<&str>,
    el: &UiElement,
) -> f32 {
    let name_score = if !el.name.trim().is_empty() {
        label_similarity(target_label, &el.name)
    } else {
        0.0
    };
    let aid_score = if el.name.trim().is_empty() && !el.automation_id.trim().is_empty() {
        label_similarity(target_label, &el.automation_id) * 0.95
    } else {
        extract_appid_aliases(&el.automation_id)
            .into_iter()
            .map(|alias| label_similarity(target_label, &alias) * 0.96)
            .fold(0.0f32, f32::max)
    };
    let base = name_score.max(aid_score);
    if base <= 0.0 {
        return 0.0;
    }

    let adjusted = match target_control_type.map(str::trim).filter(|s| !s.is_empty()) {
        Some(req_ct) => {
            if el.control_type.eq_ignore_ascii_case(req_ct) {
                base + 0.04
            } else if !el.control_type.eq_ignore_ascii_case("Custom")
                && !req_ct.eq_ignore_ascii_case("Custom")
            {
                base - 0.08
            } else {
                base
            }
        }
        None => base,
    };

    adjusted.clamp(0.0, 1.0)
}

fn center_distance_px(bounds: &RectPx, px: i32, py: i32) -> f32 {
    let (cx, cy) = bounds.center();
    ((cx - px) as f32).hypot((cy - py) as f32)
}

/// Resolve a raw model desktop pixel `(raw_px, raw_py)` using Guarded Semantic Magnetic Snap
/// (`±48 px`, `>= 0.55`), Global Foreground Label Fallback (`>= 0.85`), or Layer 2 crop-zoom detection.
pub fn resolve_click_target(
    raw_px: i32,
    raw_py: i32,
    target_label: Option<&str>,
    control_type: Option<&str>,
    snapshot: &UiaSnapshot,
) -> SnapResolution {
    let clean_label = target_label.map(str::trim).filter(|s| !s.is_empty());

    if let Some(lbl) = clean_label {
        // 1. Local magnetic search within ±48 px gated by MIN_SNAP_SIMILARITY >= 0.55.
        let mut best_local: Option<(f32, i64, f32, &UiElement)> = None;
        for el in &snapshot.elements {
            if !el.is_enabled || el.is_offscreen {
                continue;
            }
            if el.bounds.distance_to_point(raw_px, raw_py) > SNAP_RADIUS_PX as f32 {
                continue;
            }
            let sim = semantic_match_score(lbl, control_type, el);
            if sim < MIN_SNAP_SIMILARITY {
                continue;
            }
            let center_dist = center_distance_px(&el.bounds, raw_px, raw_py);
            let rank = sim - 0.0025 * center_dist;
            let area = el.bounds.area();

            let is_better = match best_local {
                None => true,
                Some((best_rank, best_area, _, _)) => {
                    rank > best_rank + 1e-6 || ((rank - best_rank).abs() <= 1e-6 && area < best_area)
                }
            };
            if is_better {
                best_local = Some((rank, area, sim, el));
            }
        }

        if let Some((_, _, sim, el)) = best_local {
            let mode = if el.bounds.contains(raw_px, raw_py) {
                SnapMode::DirectInsideHit
            } else {
                SnapMode::LocalMagnetic
            };
            return SnapResolution {
                raw_px: (raw_px, raw_py),
                final_px: el.bounds.center(),
                mode,
                matched_element: Some(el.clone()),
                similarity: sim,
                best_candidate: None,
            };
        }

        // 2. Global foreground UIA label fallback (>= 0.85 similarity anywhere in foreground window).
        let mut best_global: Option<(f32, f32, i64, &UiElement)> = None;
        for el in &snapshot.elements {
            if !el.is_enabled || el.is_offscreen {
                continue;
            }
            let sim = semantic_match_score(lbl, control_type, el);
            if sim < GLOBAL_LABEL_FALLBACK_SIMILARITY {
                continue;
            }
            let center_dist = center_distance_px(&el.bounds, raw_px, raw_py);
            let area = el.bounds.area();

            let is_better = match best_global {
                None => true,
                Some((best_sim, best_dist, best_area, _)) => {
                    sim > best_sim + 1e-6
                        || ((sim - best_sim).abs() <= 1e-6
                            && (center_dist < best_dist - 1e-3
                                || ((center_dist - best_dist).abs() <= 1e-3 && area < best_area)))
                }
            };
            if is_better {
                best_global = Some((sim, center_dist, area, el));
            }
        }

        if let Some((sim, _, _, el)) = best_global {
            return SnapResolution {
                raw_px: (raw_px, raw_py),
                final_px: el.bounds.center(),
                mode: SnapMode::GlobalUiaLabel,
                matched_element: Some(el.clone()),
                similarity: sim,
                best_candidate: None,
            };
        }
    } else {
        // Unlabeled click: match smallest enabled on-screen control containing (raw_px, raw_py)
        // so the 0 ms local risk gate catches unlabeled clicks on "Delete"/"Send" buttons.
        let mut best_hit: Option<(i64, &UiElement)> = None;
        for el in &snapshot.elements {
            if !el.is_enabled || el.is_offscreen || !el.bounds.contains(raw_px, raw_py) {
                continue;
            }
            let area = el.bounds.area();
            if best_hit.is_none_or(|(best_area, _)| area < best_area) {
                best_hit = Some((area, el));
            }
        }

        if let Some((_, el)) = best_hit {
            return SnapResolution {
                raw_px: (raw_px, raw_py),
                final_px: (raw_px, raw_py),
                mode: SnapMode::DirectInsideHit,
                matched_element: Some(el.clone()),
                similarity: 0.0,
                best_candidate: None,
            };
        }
    }

    // Track strongest near-miss UIA candidate for click-miss telemetry when falling back.
    let best_candidate = if let Some(lbl) = clean_label {
        let mut best: Option<(f32, f32, &UiElement)> = None;
        for el in &snapshot.elements {
            if !el.is_enabled || el.is_offscreen {
                continue;
            }
            let sim = semantic_match_score(lbl, control_type, el);
            let dist = center_distance_px(&el.bounds, raw_px, raw_py);
            let is_better = match best {
                None => true,
                Some((best_sim, best_dist, _)) => {
                    sim > best_sim + 1e-4
                        || ((sim - best_sim).abs() <= 1e-4 && dist < best_dist)
                }
            };
            if is_better {
                best = Some((sim, dist, el));
            }
        }
        best.map(|(sim, dist, el)| SnapCandidateDebug {
            name: el.name.clone(),
            control_type: el.control_type.clone(),
            bounds: el.bounds,
            similarity: sim,
            distance_px: dist,
        })
    } else {
        let mut closest: Option<(f32, &UiElement)> = None;
        for el in &snapshot.elements {
            if !is_interactive_for_density(el) {
                continue;
            }
            let dist = center_distance_px(&el.bounds, raw_px, raw_py);
            if closest.is_none_or(|(best_dist, _)| dist < best_dist) {
                closest = Some((dist, el));
            }
        }
        closest.map(|(dist, el)| SnapCandidateDebug {
            name: el.name.clone(),
            control_type: el.control_type.clone(),
            bounds: el.bounds,
            similarity: 0.0,
            distance_px: dist,
        })
    };

    // 3. Unmatched fallback: trigger Layer 2 crop-zoom if zero interactive UIA elements exist within 96 px.
    let has_nearby_uia = snapshot
        .elements
        .iter()
        .any(|el| is_interactive_for_density(el) && el.bounds.distance_to_point(raw_px, raw_py) <= NO_UIA_DENSITY_RADIUS_PX);

    SnapResolution {
        raw_px: (raw_px, raw_py),
        final_px: (raw_px, raw_py),
        mode: if has_nearby_uia {
            SnapMode::UnsnappedRaw
        } else {
            SnapMode::NeedsCropZoom
        },
        matched_element: None,
        similarity: 0.0,
        best_candidate,
    }
}

/// Refined `[0..1000]` crop-local coordinates returned by a [`CropZoomRefiner`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefinedCropPoint {
    pub x: f32,
    pub y: f32,
    #[serde(default)]
    pub confidence: f32,
}

pub type RefinerFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Layer 2 visual refinement backend invoked when [`SnapMode::NeedsCropZoom`] triggers.
pub trait CropZoomRefiner: Send + Sync {
    fn refine_crop<'a>(
        &'a self,
        crop_png: &'a [u8],
        target_label: Option<&'a str>,
        control_type: Option<&'a str>,
    ) -> RefinerFuture<'a, RefinedCropPoint>;
}

/// `gemini-3.5-flash-lite` single-turn HTTPS refiner for `320x320` micro-grid crop patches.
pub struct GeminiFlashLiteRefiner {
    client: reqwest::Client,
    api_key: String,
    endpoint_url: String,
}

impl std::fmt::Debug for GeminiFlashLiteRefiner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiFlashLiteRefiner")
            .field("endpoint_url", &self.endpoint_url)
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

impl GeminiFlashLiteRefiner {
    pub fn with_api_key(api_key: impl Into<String>) -> Result<Self> {
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            return Err(anyhow!("Gemini API key is empty"));
        }
        let client = reqwest::Client::builder()
            .timeout(FLASH_LITE_TIMEOUT)
            .build()
            .context("build reqwest client for GeminiFlashLiteRefiner")?;
        Ok(Self {
            client,
            api_key: key,
            endpoint_url: FLASH_LITE_ENDPOINT.to_string(),
        })
    }

    /// Read Gemini API key from `GEMINI_API_KEY` or `creds/gemini-api-key.txt` without logging it.
    pub fn from_env_or_creds() -> Result<Self> {
        let key = resolve_creds_api_key()?;
        Self::with_api_key(key)
    }

    pub fn parse_generate_content_response(body: &str) -> Result<RefinedCropPoint> {
        let root: serde_json::Value =
            serde_json::from_str(body).context("parse Flash Lite JSON response")?;
        let text = root
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.get(0))
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow!("missing candidates[0].content.parts[0].text in Flash Lite response"))?;

        let cleaned = strip_json_code_fence(text);
        let mut pt: RefinedCropPoint = serde_json::from_str(cleaned)
            .context("parse RefinedCropPoint JSON from model output")?;
        pt.x = pt.x.clamp(0.0, 1000.0);
        pt.y = pt.y.clamp(0.0, 1000.0);
        pt.confidence = pt.confidence.clamp(0.0, 1.0);
        Ok(pt)
    }
}

impl CropZoomRefiner for GeminiFlashLiteRefiner {
    fn refine_crop<'a>(
        &'a self,
        crop_png: &'a [u8],
        target_label: Option<&'a str>,
        control_type: Option<&'a str>,
    ) -> RefinerFuture<'a, RefinedCropPoint> {
        Box::pin(async move {
            let target_desc = match (target_label, control_type) {
                (Some(lbl), Some(ct)) if !lbl.trim().is_empty() => format!("{ct} '{lbl}'"),
                (Some(lbl), None) if !lbl.trim().is_empty() => format!("control '{lbl}'"),
                (_, Some(ct)) => format!("{ct} near the center reticle"),
                _ => "target element near the center reticle".to_string(),
            };

            let prompt = format!(
                "This 320x320 native screen crop has a 10x10 micro-grid (columns 0..9 across top, rows 0..9 along left) and a red center reticle. \
                 Return strict JSON {{\"x\": <0..1000>, \"y\": <0..1000>, \"confidence\": <0..1>}} for the exact click center of {target_desc} inside this cropped image."
            );

            let payload = serde_json::json!({
                "contents": [{
                    "parts": [
                        {
                            "inlineData": {
                                "mimeType": "image/png",
                                "data": encode_base64(crop_png),
                            }
                        },
                        { "text": prompt }
                    ]
                }],
                "generationConfig": {
                    "temperature": 0.0,
                    "responseMimeType": "application/json",
                    "thinkingConfig": {
                        "thinkingLevel": "minimal"
                    }
                }
            });

            let resp = self
                .client
                .post(&self.endpoint_url)
                .header("x-goog-api-key", &self.api_key)
                .json(&payload)
                .timeout(FLASH_LITE_TIMEOUT)
                .send()
                .await
                .map_err(|err| anyhow!("Flash Lite request failed: {}", err.without_url()))?;

            let status = resp.status();
            let body = resp
                .text()
                .await
                .context("read Flash Lite response body")?;
            if !status.is_success() {
                warn!(status = %status, "GeminiFlashLiteRefiner returned HTTP error");
                return Err(anyhow!("Flash Lite HTTP {status}: {body}"));
            }

            Self::parse_generate_content_response(&body)
        })
    }
}

fn strip_json_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .split_once('\n')
            .map(|(_, body)| body)
            .unwrap_or(rest);
        after_lang.trim().strip_suffix("```").unwrap_or(after_lang).trim()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_el(name: &str, control_type: &str, left: i32, top: i32, w: i32, h: i32) -> UiElement {
        UiElement {
            name: name.to_string(),
            control_type: control_type.to_string(),
            automation_id: String::new(),
            bounds: RectPx {
                left,
                top,
                right: left + w,
                bottom: top + h,
            },
            is_enabled: true,
            is_offscreen: false,
        }
    }

    #[test]
    fn label_similarity_rejects_mismatched_and_accepts_stripped_controls() {
        let mismatch = label_similarity("Save Changes", "Sync Cloud");
        assert!(
            mismatch < 0.40,
            "expected Save Changes vs Sync Cloud < 0.40, got {mismatch}"
        );

        let stripped = label_similarity("Export CSV button", "Export CSV");
        assert!(
            stripped >= 0.90,
            "expected Export CSV button vs Export CSV >= 0.90, got {stripped}"
        );

        let menu_stripped = label_similarity("Preferences menu item", "Preferences");
        assert!(menu_stripped >= 0.90);
    }

    #[test]
    fn local_magnetic_snap_rejects_mismatched_neighbor_within_radius() {
        let snapshot = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Workspace".to_string(),
            focused_control: None,
            elements: vec![make_el("Sync Cloud", "Button", 480, 100, 105, 30)],
            captured_at: Some(Instant::now()),
            scan_ms: 5.0,
        };

        // Raw click is right next to "Sync Cloud", but label is "Save Changes".
        let res = resolve_click_target(500, 115, Some("Save Changes"), Some("Button"), &snapshot);
        assert_eq!(res.mode, SnapMode::UnsnappedRaw);
        assert_eq!(res.final_px, (500, 115));
        assert!(res.matched_element.is_none());
    }

    #[test]
    fn local_magnetic_and_direct_hit_snap_to_center() {
        let snapshot = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Workspace".to_string(),
            focused_control: None,
            elements: vec![
                make_el("Run Diagnostics", "Button", 300, 100, 105, 30),
                make_el("Save Changes", "Button", 527, 400, 105, 30),
            ],
            captured_at: Some(Instant::now()),
            scan_ms: 4.2,
        };

        // Outside box by 20 px (< 48 px) -> LocalMagnetic to center (579, 415).
        let local = resolve_click_target(515, 415, Some("Save Changes"), Some("Button"), &snapshot);
        assert_eq!(local.mode, SnapMode::LocalMagnetic);
        assert_eq!(local.final_px, (579, 415));
        assert!(local.similarity >= 0.95);

        // Inside box -> DirectInsideHit to center.
        let direct = resolve_click_target(320, 110, Some("Run Diagnostics"), Some("Button"), &snapshot);
        assert_eq!(direct.mode, SnapMode::DirectInsideHit);
        assert_eq!(direct.final_px, (352, 115));
    }

    #[test]
    fn global_uia_label_fallback_recovers_distant_unique_control() {
        let snapshot = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Workspace".to_string(),
            focused_control: None,
            elements: vec![
                make_el("Sync Cloud", "Button", 620, 100, 105, 30),
                make_el("Export CSV", "Button", 400, 100, 105, 30),
            ],
            captured_at: Some(Instant::now()),
            scan_ms: 3.1,
        };

        // Raw click drifted ~350 px away near bottom-right, well outside 48 px radius of Export CSV.
        let res = resolve_click_target(800, 400, Some("Export CSV"), Some("Button"), &snapshot);
        assert_eq!(res.mode, SnapMode::GlobalUiaLabel);
        assert_eq!(res.final_px, (452, 115));
        assert_eq!(
            res.matched_element.as_ref().map(|e| e.name.as_str()),
            Some("Export CSV")
        );
        assert!(res.similarity >= GLOBAL_LABEL_FALLBACK_SIMILARITY);
    }

    #[test]
    fn unlabeled_click_selects_smallest_containing_element_and_empty_surface_requests_crop_zoom() {
        let snapshot = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Dialog".to_string(),
            focused_control: None,
            elements: vec![
                make_el("Panel", "Custom", 100, 100, 500, 300),
                make_el("Delete Account", "Button", 200, 200, 120, 32),
            ],
            captured_at: Some(Instant::now()),
            scan_ms: 2.0,
        };

        let hit = resolve_click_target(250, 215, None, None, &snapshot);
        assert_eq!(hit.mode, SnapMode::DirectInsideHit);
        assert_eq!(hit.final_px, (250, 215));
        assert_eq!(
            hit.matched_element.as_ref().map(|e| e.name.as_str()),
            Some("Delete Account")
        );

        // Far away (> 96 px from any interactive UIA element) -> NeedsCropZoom.
        let canvas_snapshot = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Figma Canvas".to_string(),
            focused_control: None,
            elements: vec![make_el("Canvas", "Document", 0, 0, 1920, 1080)],
            captured_at: Some(Instant::now()),
            scan_ms: 1.5,
        };
        let zoom = resolve_click_target(960, 540, Some("Layer Node"), None, &canvas_snapshot);
        assert_eq!(zoom.mode, SnapMode::NeedsCropZoom);
        assert_eq!(zoom.final_px, (960, 540));
    }

    #[test]
    fn live_uia_sta_worker_scans_foreground_and_shuts_down_cleanly() {
        let guard = UiaWorkerGuard::start().expect("start UIA STA worker");
        let index = guard.index();
        // Allow up to 3s for cold first-time COM/Chromium UIA tree wake-up in debug builds.
        let snap = index.fresh_snapshot(Duration::from_millis(500), Duration::from_secs(3));
        assert!(snap.captured_at.is_some());

        // Click-time 15 ms lookup guard must never stall past ~20 ms even when refreshing.
        let t0 = Instant::now();
        let _cached = index.fresh_snapshot(Duration::from_millis(500), Duration::from_millis(15));
        assert!(t0.elapsed() < Duration::from_millis(30));

        // Explicit 15 ms timeout test when snapshot is treated as stale.
        let t1 = Instant::now();
        let _bounded = index.fresh_snapshot(Duration::ZERO, Duration::from_millis(15));
        assert!(
            t1.elapsed() < Duration::from_millis(45),
            "15 ms timeout guard took {:?}",
            t1.elapsed()
        );

        drop(guard);
    }

    #[test]
    fn flash_lite_parser_and_redacted_debug_work() {
        let refiner = GeminiFlashLiteRefiner::with_api_key("super-secret-key").expect("init");
        let dbg = format!("{refiner:?}");
        assert!(!dbg.contains("super-secret-key"));
        assert!(dbg.contains("[REDACTED]"));

        let raw_json = r#"{"candidates":[{"content":{"parts":[{"text":"```json\n{\"x\": 487.5, \"y\": 512.0, \"confidence\": 0.94}\n```"}]}}]}"#;
        let pt = GeminiFlashLiteRefiner::parse_generate_content_response(raw_json).expect("parse");
        assert!((pt.x - 487.5).abs() < 1e-4);
        assert!((pt.y - 512.0).abs() < 1e-4);
        assert!((pt.confidence - 0.94).abs() < 1e-4);

        assert_eq!(encode_base64(b"PNG"), "UE5H");
    }

    fn make_el_with_aid(
        name: &str,
        control_type: &str,
        automation_id: &str,
        left: i32,
        top: i32,
        w: i32,
        h: i32,
    ) -> UiElement {
        UiElement {
            name: name.to_string(),
            control_type: control_type.to_string(),
            automation_id: automation_id.to_string(),
            bounds: RectPx {
                left,
                top,
                right: left + w,
                bottom: top + h,
            },
            is_enabled: true,
            is_offscreen: false,
        }
    }

    #[test]
    fn win11_taskbar_labels_and_appid_snap_start_and_chrome_exactly() {
        let chrome_running = make_el_with_aid(
            "Google Chrome - 1 running window pinned",
            "Button",
            "Appid: Chrome",
            873,
            1032,
            44,
            48,
        );
        let chrome_pinned = make_el_with_aid(
            "Google Chrome pinned",
            "Button",
            "Appid: Chrome",
            873,
            1032,
            44,
            48,
        );
        let start_btn = make_el_with_aid(
            "Start",
            "Button",
            "StartButton",
            828,
            1032,
            45,
            48,
        );
        let explorer_btn = make_el_with_aid(
            "File Explorer - 1 running window pinned",
            "Button",
            "Appid: Microsoft.Windows.Explorer",
            917,
            1032,
            44,
            48,
        );

        assert!(semantic_match_score("Google Chrome", Some("Button"), &chrome_running) >= 0.95);
        assert!(semantic_match_score("Chrome", Some("Button"), &chrome_running) >= 0.95);
        assert!(semantic_match_score("Google Chrome", Some("Button"), &chrome_pinned) >= 0.95);
        assert!(semantic_match_score("Chrome", Some("Button"), &chrome_pinned) >= 0.95);

        let snap = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Windows PowerShell".to_string(),
            focused_control: None,
            elements: vec![start_btn, chrome_running, explorer_btn],
            captured_at: Some(Instant::now()),
            scan_ms: 2.0,
        };

        // Failed log coordinate (877, 1058) for Start -> LocalMagnetic to center (850, 1056)
        let start_res = resolve_click_target(877, 1058, Some("Start"), Some("Button"), &snap);
        assert_eq!(start_res.mode, SnapMode::LocalMagnetic);
        assert_eq!(start_res.final_px, (850, 1056));
        assert!(start_res.similarity >= 0.99);

        // Failed log coordinate (958, 1058) is within 48 px of Chrome -> LocalMagnetic to center (895, 1056)
        let chrome_local =
            resolve_click_target(958, 1058, Some("Google Chrome"), Some("Button"), &snap);
        assert_eq!(chrome_local.mode, SnapMode::LocalMagnetic);
        assert_eq!(chrome_local.final_px, (895, 1056));
        assert!(chrome_local.similarity >= 0.95);

        // Failed log coordinate (1090, 1058) from Run 1 Turn 5 -> GlobalUiaLabel to center (895, 1056)
        let chrome_global =
            resolve_click_target(1090, 1058, Some("Google Chrome"), Some("Button"), &snap);
        assert_eq!(chrome_global.mode, SnapMode::GlobalUiaLabel);
        assert_eq!(chrome_global.final_px, (895, 1056));
        assert!(chrome_global.similarity >= 0.95);
    }

    #[test]
    fn close_button_does_not_snap_via_non_appid_automation_id_to_close_tab() {
        let close_tab = make_el_with_aid("Close Tab", "Button", "CloseButton", 211, 3, 32, 24);
        let snap = UiaSnapshot {
            foreground_hwnd: 1,
            foreground_title: "Windows PowerShell".to_string(),
            focused_control: None,
            elements: vec![close_tab],
            captured_at: Some(Instant::now()),
            scan_ms: 2.0,
        };

        // Top-right Close (1886, 15) must NOT globally snap across screen to "Close Tab" ("CloseButton").
        let res = resolve_click_target(1886, 15, Some("Close"), Some("Button"), &snap);
        assert_eq!(res.mode, SnapMode::NeedsCropZoom);
        assert!(res.matched_element.is_none());
        assert_eq!(res.final_px, (1886, 15));
        let dbg = res.best_candidate.expect("best_candidate diagnostic");
        assert_eq!(dbg.name, "Close Tab");
    }
}
