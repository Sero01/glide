use crate::core::{normalized_to_physical, EncodedFrame, ImageFormat, RawFrame, RectPx};
use anyhow::{anyhow, Context, Result};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTPUT_DESC,
};

/// Result of a single DXGI desktop duplication acquisition attempt.
pub enum AcquireOutcome {
    Frame(RawFrame),
    Timeout,
}

/// Ensures `IDXGIOutputDuplication::ReleaseFrame()` is always invoked on scope exit.
struct FrameReleaseGuard {
    dupl: IDXGIOutputDuplication,
    released: bool,
}

impl FrameReleaseGuard {
    fn new(dupl: IDXGIOutputDuplication) -> Self {
        Self {
            dupl,
            released: false,
        }
    }

    fn release_now(mut self) {
        if !self.released {
            unsafe {
                let _ = self.dupl.ReleaseFrame();
            }
            self.released = true;
        }
    }
}

impl Drop for FrameReleaseGuard {
    fn drop(&mut self) {
        if !self.released {
            unsafe {
                let _ = self.dupl.ReleaseFrame();
            }
            self.released = true;
        }
    }
}

/// GPU-backed DXGI Desktop Duplication capturer with dirty-rect tracking
/// and automatic `DXGI_ERROR_ACCESS_LOST` recovery.
pub struct DxgiCapturer {
    monitor_index: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    monitor_bounds: RectPx,
    last_bgra: Option<Arc<Vec<u8>>>,
    move_buf: Vec<u8>,
    dirty_buf: Vec<u8>,
    has_initial_frame: bool,
}

impl DxgiCapturer {
    /// Initialize DXGI Desktop Duplication on `monitor_index` (`0` = primary output).
    pub fn new(monitor_index: u32) -> Result<Self> {
        let (device, context, duplication, staging, width, height, monitor_bounds) =
            init_dxgi_pipeline(monitor_index)?;

        Ok(Self {
            monitor_index,
            device,
            context,
            duplication,
            staging,
            width,
            height,
            monitor_bounds,
            last_bgra: None,
            move_buf: Vec::with_capacity(4096),
            dirty_buf: Vec::with_capacity(4096),
            has_initial_frame: false,
        })
    }

    pub fn monitor_bounds(&self) -> RectPx {
        self.monitor_bounds
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Re-initialize the D3D11 device and `IDXGIOutputDuplication` with exponential backoff
    /// after `DXGI_ERROR_ACCESS_LOST` (UAC, lock screen, mode switch, RDP).
    pub fn recover_pipeline(&mut self) -> Result<()> {
        const MAX_ATTEMPTS: u32 = 5;
        let mut backoff_ms = 50u64;
        let mut last_err = None;

        for attempt in 1..=MAX_ATTEMPTS {
            warn!(
                attempt,
                backoff_ms,
                monitor = self.monitor_index,
                "DXGI access lost — reinitializing Desktop Duplication"
            );
            match init_dxgi_pipeline(self.monitor_index) {
                Ok((device, context, duplication, staging, width, height, monitor_bounds)) => {
                    self.device = device;
                    self.context = context;
                    self.duplication = duplication;
                    self.staging = staging;
                    self.width = width;
                    self.height = height;
                    self.monitor_bounds = monitor_bounds;
                    self.has_initial_frame = false;
                    self.last_bgra = None;
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(800);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("DXGI pipeline recovery failed")))
    }

    /// Acquire the next desktop update from DXGI within `timeout_ms`.
    /// Transparently recovers once from `DXGI_ERROR_ACCESS_LOST`.
    pub fn acquire_next_frame(&mut self, timeout_ms: u32) -> Result<AcquireOutcome> {
        let mut recovered = false;

        for attempt in 0..2 {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource = None;

            let hr = unsafe {
                self.duplication.AcquireNextFrame(
                    timeout_ms,
                    &mut frame_info,
                    &mut desktop_resource,
                )
            };

            match hr {
                Ok(()) => {
                    let guard = FrameReleaseGuard::new(self.duplication.clone());
                    // Skip cursor-only wakeups after the initial frame (pointer moved/changed, no desktop pixels updated).
                    if self.has_initial_frame
                        && frame_info.LastPresentTime == 0
                        && frame_info.TotalMetadataBufferSize == 0
                    {
                        guard.release_now();
                        return Ok(AcquireOutcome::Timeout);
                    }

                    // Start timing after AcquireNextFrame returns so capture_ms reflects GPU CopyResource + Map + copy,
                    // not DWM's 60 Hz VSync wait.
                    let copy_start = Instant::now();

                    let resource = desktop_resource
                        .ok_or_else(|| anyhow!("DXGI AcquireNextFrame returned null resource"))?;

                    let dirty_rects = self.extract_changed_rects(&frame_info);

                    // Copy GPU desktop surface to CPU-readable staging texture.
                    let frame_tex: ID3D11Texture2D = resource
                        .cast()
                        .context("cast IDXGIResource to ID3D11Texture2D")?;

                    let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe {
                        frame_tex.GetDesc(&mut tex_desc);
                    }
                    if tex_desc.Width != self.width || tex_desc.Height != self.height {
                        warn!(
                            expected_w = self.width,
                            expected_h = self.height,
                            actual_w = tex_desc.Width,
                            actual_h = tex_desc.Height,
                            "DXGI frame dimensions changed mid-flight — recovering pipeline"
                        );
                        guard.release_now();
                        if attempt == 0 {
                            self.recover_pipeline()?;
                            recovered = true;
                            continue;
                        }
                        return Err(anyhow!(
                            "DXGI frame dimensions changed ({}x{} -> {}x{})",
                            self.width,
                            self.height,
                            tex_desc.Width,
                            tex_desc.Height
                        ));
                    }

                    unsafe {
                        self.context.CopyResource(&self.staging, &frame_tex);
                    }

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    unsafe {
                        self.context
                            .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .context("Map staging texture")?;
                    }

                    let row_bytes = (self.width as usize) * 4;
                    let total_bytes = row_bytes * (self.height as usize);
                    let mut bgra = vec![0u8; total_bytes];

                    unsafe {
                        let src_ptr = mapped.pData as *const u8;
                        let pitch = mapped.RowPitch as usize;
                        if pitch == row_bytes {
                            std::ptr::copy_nonoverlapping(src_ptr, bgra.as_mut_ptr(), total_bytes);
                        } else {
                            for y in 0..(self.height as usize) {
                                let src_row = src_ptr.add(y * pitch);
                                let dst_row = bgra.as_mut_ptr().add(y * row_bytes);
                                std::ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
                            }
                        }
                        self.context.Unmap(&self.staging, 0);
                    }

                    guard.release_now();

                    let capture_ms = copy_start.elapsed().as_secs_f64() * 1000.0;
                    let effective_dirty = if !self.has_initial_frame && dirty_rects.is_empty() {
                        vec![RectPx {
                            left: 0,
                            top: 0,
                            right: self.width as i32,
                            bottom: self.height as i32,
                        }]
                    } else {
                        dirty_rects
                    };

                    let bgra = Arc::new(bgra);
                    self.has_initial_frame = true;
                    self.last_bgra = Some(Arc::clone(&bgra));

                    return Ok(AcquireOutcome::Frame(RawFrame {
                        width: self.width,
                        height: self.height,
                        monitor_bounds: self.monitor_bounds,
                        bgra,
                        dirty_rects: effective_dirty,
                        captured_at: Instant::now(),
                        capture_ms,
                        recovered_access_lost: recovered,
                    }));
                }
                Err(err) => {
                    let code = err.code();
                    if code == DXGI_ERROR_WAIT_TIMEOUT {
                        return Ok(AcquireOutcome::Timeout);
                    }
                    if (code == DXGI_ERROR_ACCESS_LOST
                        || code == DXGI_ERROR_SESSION_DISCONNECTED
                        || code == E_ACCESSDENIED)
                        && attempt == 0
                    {
                        self.recover_pipeline()?;
                        recovered = true;
                        continue;
                    }
                    return Err(err).context("DXGI AcquireNextFrame failed");
                }
            }
        }

        Err(anyhow!("DXGI AcquireNextFrame failed after recovery retry"))
    }

    /// Capture a fresh frame if the desktop changed within `timeout_ms`, otherwise
    /// return the last cached full desktop frame (essential on static screens when
    /// Silero VAD `speech_start` forces an immediate frame push).
    pub fn capture_or_cached(&mut self, timeout_ms: u32) -> Result<RawFrame> {
        // First capture after init may require a brief wait while DWM presents.
        let effective_timeout = if self.has_initial_frame {
            timeout_ms
        } else {
            timeout_ms.max(250)
        };

        match self.acquire_next_frame(effective_timeout)? {
            AcquireOutcome::Frame(frame) => Ok(frame),
            AcquireOutcome::Timeout => {
                if let Some(cached) = &self.last_bgra {
                    Ok(RawFrame {
                        width: self.width,
                        height: self.height,
                        monitor_bounds: self.monitor_bounds,
                        bgra: Arc::clone(cached),
                        dirty_rects: Vec::new(),
                        captured_at: Instant::now(),
                        capture_ms: 0.0,
                        recovered_access_lost: false,
                    })
                } else {
                    // Retry once more with a longer timeout to get the initial desktop surface.
                    match self.acquire_next_frame(500)? {
                        AcquireOutcome::Frame(frame) => Ok(frame),
                        AcquireOutcome::Timeout => Err(anyhow!(
                            "DXGI returned no initial desktop frame within 750 ms"
                        )),
                    }
                }
            }
        }
    }

    /// Extract both moved-rect destinations and dirty rects reported by DXGI for the current frame.
    fn extract_changed_rects(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) -> Vec<RectPx> {
        let mut rects = Vec::new();
        let meta_size = frame_info.TotalMetadataBufferSize as usize;
        if meta_size == 0 {
            return rects;
        }

        // 1. Move rects
        if self.move_buf.len() < meta_size {
            self.move_buf.resize(meta_size, 0);
        }
        let mut move_bytes_req = 0u32;
        let move_res = unsafe {
            self.duplication.GetFrameMoveRects(
                self.move_buf.len() as u32,
                self.move_buf.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT,
                &mut move_bytes_req,
            )
        };
        if move_res.is_ok() && move_bytes_req > 0 {
            let count = (move_bytes_req as usize) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            let slice = unsafe {
                std::slice::from_raw_parts(
                    self.move_buf.as_ptr() as *const DXGI_OUTDUPL_MOVE_RECT,
                    count,
                )
            };
            for m in slice {
                rects.push(rect_to_px(m.DestinationRect));
            }
        }

        // 2. Dirty rects
        let dirty_cap = meta_size.saturating_sub(move_bytes_req as usize).max(meta_size);
        if self.dirty_buf.len() < dirty_cap {
            self.dirty_buf.resize(dirty_cap, 0);
        }
        let mut dirty_bytes_req = 0u32;
        let dirty_res = unsafe {
            self.duplication.GetFrameDirtyRects(
                self.dirty_buf.len() as u32,
                self.dirty_buf.as_mut_ptr() as *mut RECT,
                &mut dirty_bytes_req,
            )
        };
        if dirty_res.is_ok() && dirty_bytes_req > 0 {
            let count = (dirty_bytes_req as usize) / std::mem::size_of::<RECT>();
            let slice = unsafe {
                std::slice::from_raw_parts(self.dirty_buf.as_ptr() as *const RECT, count)
            };
            for r in slice {
                rects.push(rect_to_px(*r));
            }
        }

        debug!(changed_rects = rects.len(), "DXGI frame metadata extracted");
        rects
    }
}

fn rect_to_px(r: RECT) -> RectPx {
    RectPx {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn init_dxgi_pipeline(
    monitor_index: u32,
) -> Result<(
    ID3D11Device,
    ID3D11DeviceContext,
    IDXGIOutputDuplication,
    ID3D11Texture2D,
    u32,
    u32,
    RectPx,
)> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1().context("CreateDXGIFactory1 failed")? };

    let mut global_idx = 0u32;
    let mut found: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
    let mut adapter_idx = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_idx) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e).context("IDXGIFactory1::EnumAdapters1 failed"),
        };
        let mut output_idx = 0u32;
        loop {
            let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_idx) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("IDXGIAdapter1::EnumOutputs failed"),
            };
            if global_idx == monitor_index {
                found = Some((adapter, output));
                break;
            }
            global_idx += 1;
            output_idx += 1;
        }
        if found.is_some() {
            break;
        }
        adapter_idx += 1;
    }

    let (matching_adapter, output) = found.ok_or_else(|| {
        anyhow!(
            "DXGI output {monitor_index} not found across adapters (total outputs: {global_idx})"
        )
    })?;
    let adapter_base: IDXGIAdapter = matching_adapter
        .cast()
        .context("cast IDXGIAdapter1 to IDXGIAdapter")?;

    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        // Must pass D3D_DRIVER_TYPE_UNKNOWN whenever pAdapter is Some(...), else E_INVALIDARG.
        D3D11CreateDevice(
            Some(&adapter_base),
            D3D_DRIVER_TYPE_UNKNOWN,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice failed")?;
    }

    let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
    let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

    let desc: DXGI_OUTPUT_DESC = unsafe {
        output
            .GetDesc()
            .context("IDXGIOutput::GetDesc failed")?
    };

    let bounds = rect_to_px(desc.DesktopCoordinates);

    let output1: IDXGIOutput1 = output
        .cast()
        .context("cast IDXGIOutput to IDXGIOutput1")?;
    let duplication = unsafe {
        output1
            .DuplicateOutput(&device)
            .context("IDXGIOutput1::DuplicateOutput failed")?
    };

    // Use dupl_desc.ModeDesc dimensions for staging texture so rotated displays match CopyResource.
    let dupl_desc = unsafe { duplication.GetDesc() };
    let width = dupl_desc.ModeDesc.Width;
    let height = dupl_desc.ModeDesc.Height;
    if width == 0 || height == 0 {
        return Err(anyhow!(
            "DXGI output {monitor_index} has invalid dimensions {width}x{height}"
        ));
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .context("CreateTexture2D staging texture failed")?;
    }
    let staging = staging.ok_or_else(|| anyhow!("CreateTexture2D returned null texture"))?;

    Ok((device, context, duplication, staging, width, height, bounds))
}

/// Native-resolution crop patch annotated with a `10x10` micro-grid for Layer 2 refinement.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CropZoomPatch {
    pub monitor_local_rect: RectPx,
    pub desktop_rect: RectPx,
    pub png_bytes: Vec<u8>,
}

/// Reusable SIMD downscaler + fast JPEG/PNG encoder (`<10 ms` target for 1920x1080 -> 1280x720).
pub struct FrameEncoder {
    resizer: Resizer,
    target_width: u32,
    target_height: u32,
    jpeg_quality: u8,
    dst_bgra: Image<'static>,
    rgb_buf: Vec<u8>,
    last_encoded: Option<(usize, ImageFormat, u8, EncodedFrame)>,
}

impl FrameEncoder {
    pub fn new(target_width: u32, target_height: u32, jpeg_quality: u8) -> Self {
        let dst_bgra = Image::new(target_width, target_height, PixelType::U8x4);
        let rgb_buf = vec![0u8; (target_width as usize) * (target_height as usize) * 3];
        Self {
            resizer: Resizer::new(),
            target_width,
            target_height,
            jpeg_quality: jpeg_quality.clamp(1, 100),
            dst_bgra,
            rgb_buf,
            last_encoded: None,
        }
    }

    /// Downscale BGRA raw frame to `target_width x target_height` and encode as JPEG or PNG.
    pub fn encode(&mut self, frame: &RawFrame, format: ImageFormat) -> Result<EncodedFrame> {
        let t_resize = Instant::now();

        let (out_w, out_h, bgra_slice): (u32, u32, &[u8]) =
            if frame.width == self.target_width && frame.height == self.target_height {
                (frame.width, frame.height, &frame.bgra)
            } else {
                let src = ImageRef::new(frame.width, frame.height, &frame.bgra, PixelType::U8x4)
                    .context("create source ImageRef")?;
                let opts = ResizeOptions::new()
                    .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                    .use_alpha(false);
                self.resizer
                    .resize(&src, &mut self.dst_bgra, &opts)
                    .context("fast_image_resize failed")?;
                (self.target_width, self.target_height, self.dst_bgra.buffer())
            };

        let resize_ms = t_resize.elapsed().as_secs_f64() * 1000.0;

        let t_enc = Instant::now();
        let bytes = match format {
            ImageFormat::Jpeg => {
                // Encode BGRA directly with 4:2:0 chroma subsampling (skips BGRA->RGB copy).
                encode_jpeg_bgra(bgra_slice, out_w, out_h, self.jpeg_quality)?
            }
            ImageFormat::Png => {
                bgra_to_rgb(bgra_slice, &mut self.rgb_buf);
                encode_png_rgb(&self.rgb_buf, out_w, out_h)?
            }
        };
        let encode_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

        Ok(EncodedFrame {
            format,
            width: out_w,
            height: out_h,
            source_bounds: frame.monitor_bounds,
            bytes,
            resize_ms,
            encode_ms,
        })
    }

    /// Encode `frame`, returning a cached `EncodedFrame` (`resize_ms: 0.0, encode_ms: 0.0`)
    /// in `O(1)` when `frame.bgra` pointer, `format`, and `jpeg_quality` match the previous call.
    #[allow(dead_code)]
    pub fn encode_or_cached(
        &mut self,
        frame: &RawFrame,
        format: ImageFormat,
    ) -> Result<EncodedFrame> {
        let ptr_key = Arc::as_ptr(&frame.bgra) as usize;
        if let Some((cached_ptr, cached_fmt, cached_q, cached)) = &self.last_encoded {
            if *cached_ptr == ptr_key && *cached_fmt == format && *cached_q == self.jpeg_quality {
                let mut hit = cached.clone();
                hit.resize_ms = 0.0;
                hit.encode_ms = 0.0;
                return Ok(hit);
            }
        }
        let encoded = self.encode(frame, format)?;
        self.last_encoded = Some((ptr_key, format, self.jpeg_quality, encoded.clone()));
        Ok(encoded)
    }

    /// Extract a native-resolution square crop (e.g., `320x320` for Layer 2 canvas refinement)
    /// around monitor-local `(center_x, center_y)` and encode as lossless PNG.
    #[allow(dead_code)]
    pub fn crop_native_png(
        &self,
        frame: &RawFrame,
        center_x: i32,
        center_y: i32,
        crop_size: u32,
    ) -> Result<(RectPx, Vec<u8>)> {
        let (crop_rect, rgb) = slice_native_rgb(frame, center_x, center_y, crop_size)?;
        let png_bytes = encode_png_rgb(&rgb, crop_rect.width() as u32, crop_rect.height() as u32)?;
        Ok((crop_rect, png_bytes))
    }

    /// Extract a native-resolution square crop around desktop `(desktop_px, desktop_py)`,
    /// overlay a high-contrast `10x10` micro-grid with `3x5` pixel `0..9` cell indices and
    /// a center reticle, and encode as lossless PNG for Layer 2 visual refinement.
    #[allow(dead_code)]
    pub fn crop_native_grid_png(
        &self,
        frame: &RawFrame,
        desktop_px: i32,
        desktop_py: i32,
        crop_size: u32,
    ) -> Result<CropZoomPatch> {
        let local_cx = desktop_px - frame.monitor_bounds.left;
        let local_cy = desktop_py - frame.monitor_bounds.top;
        let (monitor_local_rect, mut rgb) = slice_native_rgb(frame, local_cx, local_cy, crop_size)?;
        let size = monitor_local_rect.width();
        let reticle_x = (local_cx - monitor_local_rect.left).clamp(0, size - 1);
        let reticle_y = (local_cy - monitor_local_rect.top).clamp(0, size - 1);

        draw_micro_grid_overlay(&mut rgb, size, reticle_x, reticle_y);

        let png_bytes = encode_png_rgb(&rgb, size as u32, size as u32)?;
        let desktop_rect = RectPx {
            left: frame.monitor_bounds.left + monitor_local_rect.left,
            top: frame.monitor_bounds.top + monitor_local_rect.top,
            right: frame.monitor_bounds.left + monitor_local_rect.right,
            bottom: frame.monitor_bounds.top + monitor_local_rect.bottom,
        };
        Ok(CropZoomPatch {
            monitor_local_rect,
            desktop_rect,
            png_bytes,
        })
    }

    /// Map normalized `[0..1000]` coordinates returned inside `desktop_crop_rect`
    /// back onto physical virtual-desktop pixel coordinates.
    #[allow(dead_code)]
    pub fn map_crop_norm_to_desktop(
        desktop_crop_rect: RectPx,
        crop_norm_x: f32,
        crop_norm_y: f32,
    ) -> (i32, i32) {
        normalized_to_physical(crop_norm_x, crop_norm_y, desktop_crop_rect)
    }
}

fn slice_native_rgb(
    frame: &RawFrame,
    local_cx: i32,
    local_cy: i32,
    crop_size: u32,
) -> Result<(RectPx, Vec<u8>)> {
    let size = crop_size.min(frame.width).min(frame.height) as i32;
    if size <= 0 {
        return Err(anyhow!(
            "Cannot slice crop from empty frame {}x{}",
            frame.width,
            frame.height
        ));
    }
    let half = size / 2;
    let max_left = (frame.width as i32 - size).max(0);
    let max_top = (frame.height as i32 - size).max(0);
    let left = (local_cx - half).clamp(0, max_left);
    let top = (local_cy - half).clamp(0, max_top);

    let mut rgb = Vec::with_capacity((size as usize) * (size as usize) * 3);
    let stride = (frame.width as usize) * 4;
    for row in 0..(size as usize) {
        let y = (top as usize) + row;
        let row_start = y * stride + (left as usize) * 4;
        let row_slice = &frame.bgra[row_start..row_start + (size as usize) * 4];
        for px in row_slice.chunks_exact(4) {
            rgb.push(px[2]); // R
            rgb.push(px[1]); // G
            rgb.push(px[0]); // B
        }
    }

    Ok((
        RectPx {
            left,
            top,
            right: left + size,
            bottom: top + size,
        },
        rgb,
    ))
}

const DIGITS_3X5: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b001, 0b001, 0b001], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b001], // 9
];

#[inline]
fn blend_pixel_rgb(rgb: &mut [u8], size: i32, x: i32, y: i32, color: [u8; 3], alpha_num: u16) {
    if x < 0 || y < 0 || x >= size || y >= size {
        return;
    }
    let idx = ((y * size + x) as usize) * 3;
    let inv = 255u16 - alpha_num;
    rgb[idx] = ((u16::from(rgb[idx]) * inv + u16::from(color[0]) * alpha_num) / 255) as u8;
    rgb[idx + 1] = ((u16::from(rgb[idx + 1]) * inv + u16::from(color[1]) * alpha_num) / 255) as u8;
    rgb[idx + 2] = ((u16::from(rgb[idx + 2]) * inv + u16::from(color[2]) * alpha_num) / 255) as u8;
}

#[inline]
fn blend_adaptive_grid_pixel(rgb: &mut [u8], size: i32, x: i32, y: i32) {
    if x < 0 || y < 0 || x >= size || y >= size {
        return;
    }
    let idx = ((y * size + x) as usize) * 3;
    let luma = (u16::from(rgb[idx]) * 77 + u16::from(rgb[idx + 1]) * 150 + u16::from(rgb[idx + 2]) * 29) >> 8;
    let color = if luma > 140 { [0, 115, 215] } else { [0, 235, 255] };
    blend_pixel_rgb(rgb, size, x, y, color, 180);
}

fn draw_digit_3x5(rgb: &mut [u8], size: i32, digit: usize, ox: i32, oy: i32) {
    let glyph = DIGITS_3X5[digit.min(9)];
    // Translucent dark badge behind the 3x5 digit for readability on bright and dark UIs.
    for dy in -1..=5 {
        for dx in -1..=3 {
            blend_pixel_rgb(rgb, size, ox + dx, oy + dy, [15, 23, 42], 195);
        }
    }
    for (row_idx, row_bits) in glyph.iter().enumerate() {
        for col_idx in 0..3 {
            if (row_bits & (1 << (2 - col_idx))) != 0 {
                blend_pixel_rgb(
                    rgb,
                    size,
                    ox + col_idx,
                    oy + row_idx as i32,
                    [255, 250, 180],
                    255,
                );
            }
        }
    }
}

fn draw_micro_grid_overlay(rgb: &mut [u8], size: i32, reticle_x: i32, reticle_y: i32) {
    for i in 1..10 {
        let pos = (i * size) / 10;
        for t in 0..size {
            blend_adaptive_grid_pixel(rgb, size, pos, t);
            blend_adaptive_grid_pixel(rgb, size, t, pos);
        }
    }

    // Cell indices 0..9 along top edge (columns) and left edge (rows), avoiding corner overlap.
    let half_cell = (size / 20).max(4);
    for idx in 0..10 {
        let cell_start = (idx * size) / 10;
        let col_x = (cell_start + half_cell - 1).clamp(1, (size - 4).max(1));
        draw_digit_3x5(rgb, size, idx as usize, col_x, 3);

        let row_y = (cell_start + half_cell - 2).clamp(1, (size - 6).max(1));
        draw_digit_3x5(rgb, size, idx as usize, 3, row_y);
    }

    // Center crosshair reticle over target pixel.
    for d in -9i32..=9 {
        if d.abs() >= 2 {
            blend_pixel_rgb(rgb, size, reticle_x + d, reticle_y, [255, 55, 75], 235);
            blend_pixel_rgb(rgb, size, reticle_x, reticle_y + d, [255, 55, 75], 235);
        }
    }
    blend_pixel_rgb(rgb, size, reticle_x, reticle_y, [255, 255, 255], 255);
}

#[inline]
fn bgra_to_rgb(bgra: &[u8], rgb: &mut Vec<u8>) {
    let pixel_count = bgra.len() / 4;
    rgb.resize(pixel_count * 3, 0);
    for (src, dst) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
    }
}

fn encode_jpeg_bgra(bgra: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64 * 1024);
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
    encoder
        .encode(
            bgra,
            width as u16,
            height as u16,
            jpeg_encoder::ColorType::Bgra,
        )
        .context("jpeg-encoder encode failed")?;
    Ok(out)
}

fn encode_png_rgb(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(128 * 1024);
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::FilterType::Sub);
        let mut writer = encoder.write_header().context("PNG write_header failed")?;
        writer
            .write_image_data(rgb)
            .context("PNG write_image_data failed")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_frame(w: u32, h: u32) -> RawFrame {
        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                bgra[idx] = (x & 0xff) as u8; // B
                bgra[idx + 1] = (y & 0xff) as u8; // G
                bgra[idx + 2] = ((x ^ y) & 0xff) as u8; // R
                bgra[idx + 3] = 255;
            }
        }
        RawFrame {
            width: w,
            height: h,
            monitor_bounds: RectPx {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            },
            bgra: Arc::new(bgra),
            dirty_rects: vec![],
            captured_at: Instant::now(),
            capture_ms: 0.0,
            recovered_access_lost: false,
        }
    }

    #[test]
    fn encodes_1080p_to_720p_jpeg_and_png() {
        let frame = synthetic_frame(1920, 1080);
        let mut enc = FrameEncoder::new(1280, 720, 82);

        let jpg = enc.encode(&frame, ImageFormat::Jpeg).expect("jpeg encode");
        assert_eq!((jpg.width, jpg.height), (1280, 720));
        assert!(jpg.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));

        let png = enc.encode(&frame, ImageFormat::Png).expect("png encode");
        assert_eq!((png.width, png.height), (1280, 720));
        assert!(png.bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn crops_native_320x320_png() {
        let frame = synthetic_frame(1920, 1080);
        let enc = FrameEncoder::new(1280, 720, 82);
        let (rect, bytes) = enc.crop_native_png(&frame, 50, 50, 320).expect("crop");
        assert_eq!(rect.left, 0);
        assert_eq!(rect.top, 0);
        assert_eq!(rect.width(), 320);
        assert_eq!(rect.height(), 320);
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn crops_native_320x320_grid_with_monitor_offset_and_maps_back() {
        let mut frame = synthetic_frame(1920, 1080);
        frame.monitor_bounds = RectPx {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let enc = FrameEncoder::new(1280, 720, 82);
        let patch = enc
            .crop_native_grid_png(&frame, 2500, 540, 320)
            .expect("grid crop");

        assert_eq!(patch.monitor_local_rect.width(), 320);
        assert_eq!(patch.monitor_local_rect.height(), 320);
        assert_eq!(patch.desktop_rect.left, 1920 + patch.monitor_local_rect.left);
        assert_eq!(patch.desktop_rect.right, patch.desktop_rect.left + 320);
        assert!(patch.png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

        // Center of the crop should map back near (2500, 540) on the secondary monitor.
        let mapped_center = FrameEncoder::map_crop_norm_to_desktop(patch.desktop_rect, 500.0, 500.0);
        assert!((mapped_center.0 - 2500).abs() <= 1);
        assert!((mapped_center.1 - 540).abs() <= 1);
    }

    #[test]
    fn encode_or_cached_reuses_identical_arc_frame() {
        let frame = synthetic_frame(1920, 1080);
        let mut enc = FrameEncoder::new(1280, 720, 82);

        let first = enc.encode_or_cached(&frame, ImageFormat::Png).expect("first encode");
        assert!(first.encode_ms > 0.0 || first.resize_ms > 0.0);

        let second = enc.encode_or_cached(&frame, ImageFormat::Png).expect("cached hit");
        assert_eq!(second.resize_ms, 0.0);
        assert_eq!(second.encode_ms, 0.0);
        assert_eq!(second.bytes, first.bytes);

        // Changing format invalidates cache cleanly.
        let jpg = enc.encode_or_cached(&frame, ImageFormat::Jpeg).expect("jpeg encode");
        assert_eq!(jpg.format, ImageFormat::Jpeg);
        assert!(jpg.bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
    }
}
