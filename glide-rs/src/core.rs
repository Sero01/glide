use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Physical pixel rectangle in virtual desktop or monitor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[allow(dead_code)]
impl RectPx {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }

    pub fn intersects(&self, other: &RectPx) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }

    pub fn area(&self) -> i64 {
        i64::from(self.width()) * i64::from(self.height())
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn distance_to_point(&self, x: i32, y: i32) -> f32 {
        if self.contains(x, y) {
            return 0.0;
        }
        let right = self.right.max(self.left);
        let bottom = self.bottom.max(self.top);
        let dx = (self.left - x).max(0).max(x - right) as f32;
        let dy = (self.top - y).max(0).max(y - bottom) as f32;
        dx.hypot(dy)
    }
}

/// Output encoding format for captured frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Jpeg,
    Png,
}

#[allow(dead_code)]
impl ImageFormat {
    pub fn mime_type(&self) -> &'static str {
        match self {
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::Png => "image/png",
        }
    }
}

/// Raw BGRA desktop capture frame plus DXGI dirty rectangles.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub monitor_bounds: RectPx,
    /// Tightly packed BGRA8 pixels (`width * height * 4`), shared zero-copy across cached frames.
    pub bgra: Arc<Vec<u8>>,
    /// Dirty rectangles in monitor-local pixel coordinates reported by DXGI.
    pub dirty_rects: Vec<RectPx>,
    pub captured_at: Instant,
    pub capture_ms: f64,
    pub recovered_access_lost: bool,
}

/// Downscaled & encoded frame ready for transport or disk export.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub source_bounds: RectPx,
    pub bytes: Vec<u8>,
    pub resize_ms: f64,
    pub encode_ms: f64,
}

/// Cached UI Automation control node populated by the Phase 2 STA worker.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiElement {
    pub name: String,
    pub control_type: String,
    #[serde(default)]
    pub automation_id: String,
    pub bounds: RectPx,
    pub is_enabled: bool,
    pub is_offscreen: bool,
}

/// Immutable foreground UIA snapshot published via `ArcSwap`.
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct UiaSnapshot {
    pub foreground_hwnd: isize,
    pub foreground_title: String,
    pub focused_control: Option<String>,
    pub elements: Vec<UiElement>,
    pub captured_at: Option<Instant>,
    pub scan_ms: f64,
}

/// Normalized `[0..1000]` click/input action emitted by a model transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Click {
        /// Normalized X coordinate `[0..1000]` relative to target monitor.
        x: f32,
        /// Normalized Y coordinate `[0..1000]` relative to target monitor.
        y: f32,
        target_label: Option<String>,
        control_type: Option<String>,
        button: MouseButton,
        double_click: bool,
    },
    Move {
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_y: i32,
    },
    TypeText {
        text: String,
        press_enter: bool,
    },
    KeyChord {
        /// Key names such as `["ctrl", "c"]`, `["alt", "tab"]`, `["enter"]`.
        keys: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

/// Outcome returned by the local Windows action executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExecutionOutcome {
    Ok {
        detail: String,
        elapsed_ms: f64,
    },
    BlockedElevatedWindow {
        detail: String,
    },
    AbortedByKillSwitch {
        reason: String,
    },
    BlockedByRiskGate {
        reason: String,
    },
    Error {
        message: String,
    },
}

/// Runtime harness configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub monitor_index: u32,
    pub target_width: u32,
    pub target_height: u32,
    pub frame_format: ImageFormat,
    pub jpeg_quality: u8,
    pub mouse_takeover_px: i32,
    pub esc_double_tap_ms: u64,
    pub clipboard_paste_threshold: usize,
    pub clipboard_restore_delay_ms: u64,
    pub enforce_risk_gate: bool,
    pub silent_act_mode: bool,
    pub risk_countdown_ms: u64,
    pub enable_hud: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            monitor_index: 0,
            target_width: 1280,
            target_height: 720,
            frame_format: ImageFormat::Png,
            jpeg_quality: 82,
            mouse_takeover_px: 30,
            esc_double_tap_ms: 400,
            clipboard_paste_threshold: 15,
            clipboard_restore_delay_ms: 90,
            enforce_risk_gate: true,
            silent_act_mode: true,
            risk_countdown_ms: 2000,
            enable_hud: true,
        }
    }
}

/// Timing telemetry record for local pipeline benchmarking.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrameBenchStats {
    pub format: String,
    pub samples: usize,
    pub fresh_dxgi_frames: usize,
    pub cached_static_frames: usize,
    pub total_dirty_rects: usize,
    pub avg_fresh_capture_ms: f64,
    pub p50_fresh_capture_ms: f64,
    pub p95_fresh_capture_ms: f64,
    pub avg_resize_ms: f64,
    pub avg_encode_ms: f64,
    pub avg_pipeline_ms: f64,
    pub avg_bytes: usize,
    pub access_lost_recoveries: usize,
}

/// Convert normalized `[0..1000]` coordinates to physical pixel coordinates
/// on the given monitor bounds (Per-Monitor DPI v2 aware).
pub fn normalized_to_physical(x_norm: f32, y_norm: f32, bounds: RectPx) -> (i32, i32) {
    let clamped_x = x_norm.clamp(0.0, 1000.0) / 1000.0;
    let clamped_y = y_norm.clamp(0.0, 1000.0) / 1000.0;
    let w = (bounds.width() - 1).max(1) as f32;
    let h = (bounds.height() - 1).max(1) as f32;
    let px = bounds.left + (clamped_x * w).round() as i32;
    let py = bounds.top + (clamped_y * h).round() as i32;
    (px, py)
}

/// Convert physical desktop pixel coordinates `(px, py)` back into `[0..1000]`
/// coordinates relative to the given monitor bounds.
pub fn physical_to_normalized(px: i32, py: i32, bounds: RectPx) -> (f32, f32) {
    let w = (bounds.width() - 1).max(1) as f32;
    let h = (bounds.height() - 1).max(1) as f32;
    let nx = (((px - bounds.left) as f32) / w * 1000.0).clamp(0.0, 1000.0);
    let ny = (((py - bounds.top) as f32) / h * 1000.0).clamp(0.0, 1000.0);
    (nx, ny)
}

/// Encode bytes as standard Base64 (`A-Za-z0-9+/` with `=` padding).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);

        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decode standard Base64, ignoring ASCII whitespace (`' '`, `'\n'`, `'\r'`, `'\t'`).
pub fn decode_base64(b64: &str) -> std::result::Result<Vec<u8>, String> {
    fn val(b: u8) -> std::result::Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte: 0x{b:02X}")),
        }
    }

    let cleaned: Vec<u8> = b64
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if cleaned.len() % 4 != 0 {
        return Err(format!(
            "invalid base64 length {} (must be a multiple of 4)",
            cleaned.len()
        ));
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let num_quads = cleaned.len() / 4;
    for (idx, quad) in cleaned.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == num_quads;
        let pad_count = quad.iter().rev().take_while(|&&b| b == b'=').count();
        if pad_count > 2 || (!is_last && pad_count > 0) {
            return Err("unexpected '=' padding in base64 stream".to_string());
        }
        if quad.iter().take(4 - pad_count).any(|&b| b == b'=') {
            return Err("malformed '=' padding inside base64 quartet".to_string());
        }

        let v0 = u32::from(val(quad[0])?);
        let v1 = u32::from(val(quad[1])?);
        let v2 = if pad_count >= 2 { 0 } else { u32::from(val(quad[2])?) };
        let v3 = if pad_count >= 1 { 0 } else { u32::from(val(quad[3])?) };

        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xFF) as u8);
        if pad_count < 2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if pad_count == 0 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Locate a credential or workspace-relative file across cwd, workspace root, and executable ancestors.
pub fn resolve_creds_path(rel: &str) -> Option<PathBuf> {
    let direct = Path::new(rel);
    if direct.exists() {
        return Some(direct.to_path_buf());
    }
    if let Some(parent) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        let workspace_rel = parent.join(rel);
        if workspace_rel.exists() {
            return Some(workspace_rel);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let candidate = ancestor.join(rel);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolve the Gemini API key from `GEMINI_API_KEY` or `creds/gemini-api-key.txt`
/// without ever logging or embedding the secret in errors.
pub fn resolve_creds_api_key() -> Result<String> {
    if let Ok(val) = std::env::var("GEMINI_API_KEY") {
        let trimmed = val.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }

    let key_path = resolve_creds_path("creds/gemini-api-key.txt").ok_or_else(|| {
        anyhow!("Gemini API key not found in GEMINI_API_KEY or creds/gemini-api-key.txt")
    })?;
    let raw = std::fs::read_to_string(&key_path)
        .with_context(|| format!("read key file {}", key_path.display()))?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Err(anyhow!("Gemini API key file {} is empty", key_path.display()));
    }
    Ok(trimmed)
}

/// Strip URL query strings (`?key=...`) before logging or surfacing errors.
pub fn sanitize_url_for_log(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_maps_accurately_to_1080p() {
        let bounds = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(normalized_to_physical(0.0, 0.0, bounds), (0, 0));
        assert_eq!(normalized_to_physical(1000.0, 1000.0, bounds), (1919, 1079));
        assert_eq!(normalized_to_physical(500.0, 500.0, bounds), (960, 540));

        let (nx, ny) = physical_to_normalized(960, 540, bounds);
        assert!((nx - 500.0).abs() < 1.0);
        assert!((ny - 500.0).abs() < 1.0);
    }

    #[test]
    fn base64_encode_decode_round_trip() {
        assert_eq!(encode_base64(b"PNG"), "UE5H");
        assert_eq!(decode_base64("UE5H").unwrap(), b"PNG");
        assert_eq!(decode_base64("U E\n5\r\nH\t").unwrap(), b"PNG");

        for len in 0..=19 {
            let input: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(11)).collect();
            let b64 = encode_base64(&input);
            let decoded = decode_base64(&b64).expect("decode round trip");
            assert_eq!(decoded, input, "failed round trip at len={len}");
        }

        assert!(decode_base64("ABC").is_err());
        assert!(decode_base64("AB=D").is_err());
        assert!(decode_base64("AB$D").is_err());
        assert_eq!(
            sanitize_url_for_log("wss://example.com/ws?key=secret"),
            "wss://example.com/ws"
        );
    }

    #[test]
    fn normalized_maps_secondary_monitor_offset() {
        let bounds = RectPx {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert_eq!(normalized_to_physical(0.0, 500.0, bounds), (1920, 540));
        assert_eq!(normalized_to_physical(500.0, 500.0, bounds), (2880, 540));
    }

    #[test]
    fn rect_intersection_checks() {
        let a = RectPx {
            left: 100,
            top: 100,
            right: 200,
            bottom: 200,
        };
        let b = RectPx {
            left: 150,
            top: 150,
            right: 250,
            bottom: 250,
        };
        let c = RectPx {
            left: 200,
            top: 200,
            right: 300,
            bottom: 300,
        };
        assert!(a.intersects(&b));
        assert!(!a.intersects(&c));
        assert!(a.contains(100, 100));
        assert!(!a.contains(200, 150));
        assert_eq!(a.distance_to_point(150, 150), 0.0);
        assert_eq!(a.distance_to_point(248, 150), 48.0);
        assert!((a.distance_to_point(97, 96) - 5.0).abs() < 1e-5);
        assert_eq!(Config::default().frame_format, ImageFormat::Png);
    }
}
