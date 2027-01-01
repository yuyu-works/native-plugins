//! macOS native backend powered by `KettuRDBridge.swift`:
//! - Zero-copy ScreenCaptureKit capture (`CVPixelBuffer` handoff + `SCStreamFrameInfo.dirtyRects`)
//! - Truly asynchronous VideoToolbox hardware H.264 encoder (low-latency rate control, zero
//!   `VTCompressionSessionCompleteFrames` blocking, zero periodic 5s IDR storms)
//! - Local-cursor separation (`showsCursor = false` + deduplicated `cursor.state` stream)
//! - ImageIO JPEG, CoreGraphics CGEvent input, and TCC Screen Recording / Accessibility permissions

#![cfg(target_os = "macos")]

#[cfg(test)]
#[path = "macos_clicks_live.rs"]
mod live_clicks;

use crate::capture_feed::CaptureTarget;
use crate::cursor::{CursorImage, CursorState};
use crate::encoder::{
    resize_bgra_if_needed, AsyncEncodedOutput, EncodeOptions, EncodeSubmitResult, EncodedFrame,
    FrameEncodeMeta, VideoEncoder,
};
use crate::keymap::{
    w3c_code_to_macos_keycode, MAC_FLAG_ALTERNATE, MAC_FLAG_COMMAND, MAC_FLAG_CONTROL,
    MAC_FLAG_SHIFT,
};
use crate::mac_input::{MacInput, MacKeyEvent};
use crate::platform::{
    CaptureEvent, CaptureStream, CapturedFrame, FrameBacking, InputResult, PlatformBackend,
};
use rd_protocol::stdio::CoverRequest;
use rd_protocol::{
    build_avcc_config, CursorShape, DisplayInfo, MouseButton, MouseButtonAction, PermissionKind,
    PermissionsState, RemoteDesktopInputEvent,
};
use rd_protocol::{ModifierKey, PluginStdioMessage};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

type CaptureFrameCallback = extern "C" fn(
    user_data: *mut c_void,
    retained_pixel_buffer: *mut c_void,
    width: u32,
    height: u32,
    timestamp_us: u64,
    dirty_state: i32,
    cursor_included: bool,
    status: i32,
);

type VTEncodedCallback = extern "C" fn(
    user_data: *mut c_void,
    frame_tag: u64,
    avcc_ptr: *const u8,
    avcc_len: usize,
    sps_ptr: *const u8,
    sps_len: usize,
    pps_ptr: *const u8,
    pps_len: usize,
    is_keyframe: bool,
    is_hardware: bool,
    status: i32,
);

extern "C" {
    fn kettu_rd_macos_init_main_thread();
    fn kettu_rd_macos_run_main_loop();
    fn kettu_rd_macos_stop_main_loop();
    fn kettu_rd_macos_lock_screen();
    fn kettu_rd_macos_is_locked() -> bool;
    fn kettu_rd_macos_cover(
        request: *const c_char,
        callback: extern "C" fn(*const c_char),
    ) -> *mut c_char;

    fn kettu_rd_macos_free_string(ptr: *mut c_char);
    fn kettu_rd_macos_free_bytes(ptr: *mut u8);
    fn kettu_rd_macos_pixel_buffer_release(ptr: *mut c_void);
    fn kettu_rd_macos_pixel_buffer_lock_bgra(
        ptr: *mut c_void,
        out_data: *mut *const u8,
        out_stride: *mut usize,
    ) -> bool;
    fn kettu_rd_macos_pixel_buffer_unlock(ptr: *mut c_void);

    fn kettu_rd_macos_check_screen_recording() -> bool;
    fn kettu_rd_macos_check_accessibility() -> bool;
    fn kettu_rd_macos_request_screen_recording() -> bool;
    fn kettu_rd_macos_request_accessibility() -> bool;
    fn kettu_rd_macos_list_displays() -> *mut c_char;

    fn kettu_rd_macos_capture_state(display_id: u32) -> u64;
    fn kettu_rd_macos_capture_create(
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        shows_cursor: bool,
        callback: CaptureFrameCallback,
        user_data: *mut c_void,
        expected_state: u64,
    ) -> *mut c_void;
    fn kettu_rd_macos_capture_reconfigure(
        handle: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        shows_cursor: bool,
    ) -> bool;
    fn kettu_rd_macos_capture_destroy(handle: *mut c_void);

    fn kettu_rd_macos_vt_create(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        callback: VTEncodedCallback,
        user_data: *mut c_void,
        out_is_hardware: *mut bool,
    ) -> *mut c_void;
    fn kettu_rd_macos_vt_update_bitrate(handle: *mut c_void, bitrate_bps: u32);
    fn kettu_rd_macos_vt_update_fps(handle: *mut c_void, fps: u32);
    fn kettu_rd_macos_vt_encode_pixel_buffer(
        handle: *mut c_void,
        pixel_buffer: *mut c_void,
        timestamp_us: u64,
        force_keyframe: bool,
        quality_refine: bool,
        frame_tag: u64,
    ) -> bool;
    fn kettu_rd_macos_vt_encode_bgra(
        handle: *mut c_void,
        data: *const u8,
        width: u32,
        height: u32,
        stride: usize,
        timestamp_us: u64,
        force_keyframe: bool,
        quality_refine: bool,
        frame_tag: u64,
    ) -> bool;
    fn kettu_rd_macos_vt_destroy(handle: *mut c_void);

    fn kettu_rd_macos_encode_jpeg(
        bgra_data: *const u8,
        width: u32,
        height: u32,
        stride: usize,
        quality_percent: u8,
        out_len: *mut usize,
    ) -> *mut u8;

    fn kettu_rd_macos_cursor_state(
        display_id: u32,
        out_x: *mut f64,
        out_y: *mut f64,
        out_visible: *mut bool,
        out_shape: *mut u8,
        previous: u64,
        context: *mut c_void,
        accept: Option<extern "C" fn(*mut c_void, u8, u8, u8, u8, *const u8, usize) -> bool>,
    ) -> u64;
    fn kettu_rd_macos_mouse_move(
        display_id: u32,
        norm_x: f64,
        norm_y: f64,
        dragging_button: i32,
    ) -> bool;
    fn kettu_rd_macos_mouse_move_rel(
        display_id: u32,
        dx: f64,
        dy: f64,
        dragging_button: i32,
        out_norm_x: *mut f64,
        out_norm_y: *mut f64,
    ) -> bool;
    fn kettu_rd_macos_mouse_button(
        display_id: u32,
        button: u8,
        action: u8,
        has_pos: bool,
        norm_x: f64,
        norm_y: f64,
        modifier_flags: u64,
        click_state: u8,
    ) -> bool;
    fn kettu_rd_macos_wheel(wheel_x: i32, wheel_y: i32) -> bool;
    fn kettu_rd_macos_zoom(phase: i64, amount: f64) -> bool;
    fn kettu_rd_macos_key(keycode: u16, is_down: bool, modifier_flags: u64) -> bool;
    fn kettu_rd_macos_text(utf16_ptr: *const u16, utf16_len: usize, modifier_flags: u64) -> bool;
}

/// Initializes AppKit accessory activation policy and captures `CFRunLoopGetMain()` on the OS main thread.
pub fn init_main_thread() {
    unsafe { kettu_rd_macos_init_main_thread() };
}

/// Blocks the macOS OS main thread pumping `CFRunLoopRunInMode` so `ScreenCaptureKit` XPC callbacks
/// and main-queue AppKit queries are serviced continuously until `stop_main_loop()` is called.
pub fn run_main_loop() {
    unsafe { kettu_rd_macos_run_main_loop() };
}

/// Signals `run_main_loop()` on the macOS OS main thread to exit cleanly.
pub fn stop_main_loop() {
    unsafe { kettu_rd_macos_stop_main_loop() };
}

/// Owned, `CFRetain`'d macOS `CVPixelBuffer` handle passed zero-copy from ScreenCaptureKit to VideoToolbox.
#[derive(Debug)]
pub struct RetainedPixelBuffer {
    ptr: *mut c_void,
    height: u32,
}

// Safety: CoreVideo `CVPixelBuffer` supports read-only locking and VideoToolbox submission across threads,
// and `Drop` invokes `CFRelease` exactly once when the final `Arc<CapturedFrame>` drops.
unsafe impl Send for RetainedPixelBuffer {}
unsafe impl Sync for RetainedPixelBuffer {}

impl RetainedPixelBuffer {
    /// Wraps an already-retained `CVPixelBufferRef` pointer returned across FFI.
    ///
    /// # Safety
    /// `ptr` must be a valid non-null retained `CVPixelBuffer` with positive height.
    unsafe fn from_retained(ptr: *mut c_void, height: u32) -> Self {
        Self { ptr, height }
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }

    /// Locks the pixel buffer read-only on demand (used only for OpenH264 / JPEG fallback or
    /// when `dirtyRects` was unavailable) and guarantees unlock before returning.
    pub fn with_locked_bgra<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> Option<R> {
        let mut data_ptr: *const u8 = std::ptr::null();
        let mut stride: usize = 0;
        let locked = unsafe {
            kettu_rd_macos_pixel_buffer_lock_bgra(self.ptr, &mut data_ptr, &mut stride)
        };
        if !locked || data_ptr.is_null() || stride == 0 {
            return None;
        }
        struct UnlockGuard(*mut c_void);
        impl Drop for UnlockGuard {
            fn drop(&mut self) {
                unsafe { kettu_rd_macos_pixel_buffer_unlock(self.0) };
            }
        }
        let _unlock = UnlockGuard(self.ptr);
        let byte_len = stride.saturating_mul(self.height as usize);
        let slice = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
        Some(f(slice, stride))
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { kettu_rd_macos_pixel_buffer_release(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

type VtSyncReply = (u64, Result<Option<EncodedFrame>, String>);

enum VtOutputSink {
    /// Truly asynchronous session mode: VideoToolbox completion thread pushes straight to Tokio channel.
    Async {
        tx: mpsc::UnboundedSender<AsyncEncodedOutput>,
        pending_meta: Mutex<HashMap<u64, FrameEncodeMeta>>,
    },
    /// Synchronous caller / unit-test mode: awaits async VT callback via a std channel (no `CompleteFrames`).
    Sync { tx: Mutex<std_mpsc::Sender<VtSyncReply>> },
}

struct VtCallbackCtx {
    sink: VtOutputSink,
    last_avcc: Mutex<Option<Vec<u8>>>,
}

extern "C" fn vt_async_trampoline(
    user_data: *mut c_void,
    frame_tag: u64,
    avcc_ptr: *const u8,
    avcc_len: usize,
    sps_ptr: *const u8,
    sps_len: usize,
    pps_ptr: *const u8,
    pps_len: usize,
    is_keyframe: bool,
    is_hardware: bool,
    status: i32,
) {
    if user_data.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_data as *const VtCallbackCtx) };
    let encoded_at = Instant::now();

    let result: Result<Option<EncodedFrame>, String> = if status == 1 {
        // Benign rate-control drop from VideoToolbox (encoder DPB intact).
        Ok(None)
    } else if status != 0 || avcc_ptr.is_null() || avcc_len == 0 {
        Err(format!("VideoToolbox async encode failed (status={status})"))
    } else {
        let sample = unsafe { std::slice::from_raw_parts(avcc_ptr, avcc_len) }.to_vec();
        let mut avcc_config =
            if !sps_ptr.is_null() && sps_len > 0 && !pps_ptr.is_null() && pps_len > 0 {
                let sps = unsafe { std::slice::from_raw_parts(sps_ptr, sps_len) };
                let pps = unsafe { std::slice::from_raw_parts(pps_ptr, pps_len) };
                build_avcc_config(sps, pps).ok()
            } else {
                None
            };
        {
            let mut last = ctx.last_avcc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref cfg) = avcc_config {
                *last = Some(cfg.clone());
            } else if is_keyframe {
                avcc_config = last.clone();
            }
        }
        Ok(Some(EncodedFrame {
            avcc_config,
            payload: sample,
            is_keyframe,
            hardware_encoded: is_hardware,
        }))
    };

    match &ctx.sink {
        VtOutputSink::Async { tx, pending_meta } => {
            let meta = pending_meta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&frame_tag);
            if let Some(meta) = meta {
                let frame = match result {
                    Ok(frame) => frame,
                    Err(_) => None,
                };
                let _ = tx.send(AsyncEncodedOutput {
                    frame,
                    meta,
                    encoded_at,
                });
            }
        }
        VtOutputSink::Sync { tx } => {
            if let Ok(sender) = tx.lock() {
                let _ = sender.send((frame_tag, result));
            }
        }
    }
}

/// Truly asynchronous VideoToolbox hardware H.264 encoder wrapper implementing `VideoEncoder`.
pub struct VideoToolboxH264Encoder {
    handle: *mut c_void,
    ctx_ptr: *mut VtCallbackCtx,
    sync_rx: Option<std_mpsc::Receiver<VtSyncReply>>,
    width: u32,
    height: u32,
    is_hardware: bool,
    next_tag: AtomicU64,
}

// Safety: `VideoToolboxH264Encoder` owns its `VTCompressionSession` exclusively and is only
// submitted sequentially from one viewer encoding worker; `Drop` invalidates VT before freeing `ctx_ptr`.
unsafe impl Send for VideoToolboxH264Encoder {}

impl VideoToolboxH264Encoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        async_output_tx: Option<mpsc::UnboundedSender<AsyncEncodedOutput>>,
    ) -> Option<Self> {
        let even_w = (width & !1).max(16);
        let even_h = (height & !1).max(16);

        let (sink, sync_rx) = match async_output_tx {
            Some(tx) => (
                VtOutputSink::Async {
                    tx,
                    pending_meta: Mutex::new(HashMap::with_capacity(8)),
                },
                None,
            ),
            None => {
                let (tx, rx) = std_mpsc::channel();
                (VtOutputSink::Sync { tx: Mutex::new(tx) }, Some(rx))
            }
        };

        let ctx_ptr = Box::into_raw(Box::new(VtCallbackCtx {
            sink,
            last_avcc: Mutex::new(None),
        }));

        let mut is_hw = false;
        let handle = unsafe {
            kettu_rd_macos_vt_create(
                even_w,
                even_h,
                fps,
                bitrate_bps,
                vt_async_trampoline,
                ctx_ptr.cast(),
                &mut is_hw,
            )
        };
        if handle.is_null() {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            return None;
        }
        Some(Self {
            handle,
            ctx_ptr,
            sync_rx,
            width: even_w,
            height: even_h,
            is_hardware: is_hw,
            next_tag: AtomicU64::new(1),
        })
    }

    fn alloc_tag(&self) -> u64 {
        self.next_tag.fetch_add(1, Ordering::Relaxed)
    }

    fn is_async_sink(&self) -> bool {
        self.sync_rx.is_none()
    }
}

impl Drop for VideoToolboxH264Encoder {
    fn drop(&mut self) {
        // Fence callbacks and invalidate VTCompressionSession FIRST (while VTH264Encoder is still
        // strongly retained outside `deinit`), guaranteeing no further callbacks can access
        // `ctx_ptr`, THEN reclaim `ctx_ptr` and release any un-emitted async in-flight slots.
        if !self.handle.is_null() {
            unsafe { kettu_rd_macos_vt_destroy(self.handle) };
            self.handle = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            let ctx = unsafe { Box::from_raw(self.ctx_ptr) };
            self.ctx_ptr = std::ptr::null_mut();
            if let VtOutputSink::Async { tx, pending_meta } = &ctx.sink {
                let mut guard = pending_meta.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                for (_, meta) in guard.drain() {
                    let _ = tx.send(AsyncEncodedOutput {
                        frame: None,
                        meta,
                        encoded_at: now,
                    });
                }
            }
        }
    }
}

impl VideoEncoder for VideoToolboxH264Encoder {
    fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn update_fps(&mut self, fps: u32) {
        unsafe { kettu_rd_macos_vt_update_fps(self.handle, fps) };
    }

    fn update_bitrate(&mut self, bitrate_bps: u32) {
        unsafe { kettu_rd_macos_vt_update_bitrate(self.handle, bitrate_bps) };
    }

    fn encode_bgra_with_options(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        timestamp_us: u64,
        options: EncodeOptions,
    ) -> Result<Option<EncodedFrame>, String> {
        if width != self.width || height != self.height {
            return Err(format!(
                "VideoToolbox dimension mismatch: expected {}x{}, got {}x{}",
                self.width, self.height, width, height
            ));
        }
        let tag = self.alloc_tag();
        let ok = unsafe {
            kettu_rd_macos_vt_encode_bgra(
                self.handle,
                bgra.as_ptr(),
                width,
                height,
                stride,
                timestamp_us,
                options.force_keyframe,
                options.quality_refine,
                tag,
            )
        };
        if !ok {
            return Err("VideoToolbox async submit failed".into());
        }
        let Some(ref rx) = self.sync_rx else {
            return Ok(None);
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("VideoToolbox async output timed out".into());
            }
            match rx.recv_timeout(rem) {
                Ok((got_tag, res)) if got_tag == tag => return res,
                Ok(_) => continue,
                Err(_) => return Err("VideoToolbox async output timed out".into()),
            }
        }
    }

    fn submit_captured(
        &mut self,
        frame: &CapturedFrame,
        options: EncodeOptions,
        meta: FrameEncodeMeta,
    ) -> Result<EncodeSubmitResult, String> {
        if !self.is_async_sink() {
            // Sync mode (unit tests): use default path.
            let (tw, th) = self.dimensions();
            if let FrameBacking::MacPixelBuffer(ref pb) = frame.backing {
                if frame.width == tw && frame.height == th {
                    let tag = self.alloc_tag();
                    let ok = unsafe {
                        kettu_rd_macos_vt_encode_pixel_buffer(
                            self.handle,
                            pb.as_ptr(),
                            frame.timestamp_us,
                            options.force_keyframe,
                            options.quality_refine,
                            tag,
                        )
                    };
                    if !ok {
                        return Err("VideoToolbox pixel-buffer submit failed".into());
                    }
                    let rx = self.sync_rx.as_ref().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    loop {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err("VideoToolbox pixel-buffer async timeout".into());
                        }
                        match rx.recv_timeout(rem) {
                            Ok((got_tag, res)) if got_tag == tag => {
                                return res.map(EncodeSubmitResult::Immediate);
                            }
                            Ok(_) => continue,
                            Err(_) => return Err("VideoToolbox pixel-buffer async timeout".into()),
                        }
                    }
                }
            }
            let encoded = frame
                .with_bgra(|bgra, stride| {
                    if frame.width != tw || frame.height != th {
                        let (resized, r_stride) =
                            resize_bgra_if_needed(bgra, frame.width, frame.height, stride, tw, th);
                        self.encode_bgra_with_options(
                            &resized,
                            tw,
                            th,
                            r_stride,
                            frame.timestamp_us,
                            options,
                        )
                    } else {
                        self.encode_bgra_with_options(
                            bgra,
                            frame.width,
                            frame.height,
                            stride,
                            frame.timestamp_us,
                            options,
                        )
                    }
                })
                .ok_or_else(|| "Captured frame pixel buffer unavailable".to_string())??;
            return Ok(EncodeSubmitResult::Immediate(encoded));
        }

        // Truly asynchronous session path: register metadata and return immediately after submit.
        let tag = self.alloc_tag();
        let ctx = unsafe { &*self.ctx_ptr };
        if let VtOutputSink::Async { pending_meta, .. } = &ctx.sink {
            pending_meta
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tag, meta);
        }

        let submitted = match &frame.backing {
            FrameBacking::MacPixelBuffer(pb)
                if frame.width == self.width && frame.height == self.height =>
            {
                // Zero-copy fast path: CVPixelBuffer straight into VTCompressionSessionEncodeFrame!
                unsafe {
                    kettu_rd_macos_vt_encode_pixel_buffer(
                        self.handle,
                        pb.as_ptr(),
                        frame.timestamp_us,
                        options.force_keyframe,
                        options.quality_refine,
                        tag,
                    )
                }
            }
            _ => {
                let (tw, th) = (self.width, self.height);
                frame
                    .with_bgra(|bgra, stride| {
                        if frame.width != tw || frame.height != th {
                            let (resized, r_stride) = resize_bgra_if_needed(
                                bgra,
                                frame.width,
                                frame.height,
                                stride,
                                tw,
                                th,
                            );
                            unsafe {
                                kettu_rd_macos_vt_encode_bgra(
                                    self.handle,
                                    resized.as_ptr(),
                                    tw,
                                    th,
                                    r_stride,
                                    frame.timestamp_us,
                                    options.force_keyframe,
                                    options.quality_refine,
                                    tag,
                                )
                            }
                        } else {
                            unsafe {
                                kettu_rd_macos_vt_encode_bgra(
                                    self.handle,
                                    bgra.as_ptr(),
                                    frame.width,
                                    frame.height,
                                    stride,
                                    frame.timestamp_us,
                                    options.force_keyframe,
                                    options.quality_refine,
                                    tag,
                                )
                            }
                        }
                    })
                    .unwrap_or(false)
            }
        };

        if !submitted {
            if let VtOutputSink::Async { pending_meta, .. } = &ctx.sink {
                pending_meta
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&tag);
            }
            return Err("VideoToolbox async frame submission failed".into());
        }

        Ok(EncodeSubmitResult::SubmittedAsync)
    }
}

/// Encodes BGRA directly via Apple ImageIO hardware/accelerated JPEG encoder, returning `None` on failure.
pub fn encode_jpeg_imageio(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    quality: u8,
) -> Option<Vec<u8>> {
    let mut out_len: usize = 0;
    let ptr = unsafe {
        kettu_rd_macos_encode_jpeg(bgra.as_ptr(), width, height, stride, quality, &mut out_len)
    };
    if ptr.is_null() || out_len == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, out_len) }.to_vec();
    unsafe { kettu_rd_macos_free_bytes(ptr) };
    Some(bytes)
}

/// ScreenCaptureKit live display capture stream with zero-copy `CVPixelBuffer` handoff and
/// lightweight local-cursor state monitoring.
struct MacOsCaptureStream {
    handle: *mut c_void,
    ctx_ptr: *mut CaptureCallbackCtx,
    cursor_stop: Arc<AtomicBool>,
    cursor_enabled: Arc<AtomicBool>,
}

unsafe impl Send for MacOsCaptureStream {}

struct CaptureCallbackCtx {
    interrupted: Arc<tokio::sync::Semaphore>,
    display_id: u32,
    tx: mpsc::Sender<CaptureEvent>,
}

extern "C" fn capture_trampoline(
    user_data: *mut c_void,
    retained_pixel_buffer: *mut c_void,
    width: u32,
    height: u32,
    timestamp_us: u64,
    dirty_state: i32,
    cursor_included: bool,
    status: i32,
) {
    if user_data.is_null() {
        if !retained_pixel_buffer.is_null() {
            unsafe { kettu_rd_macos_pixel_buffer_release(retained_pixel_buffer) };
        }
        return;
    }
    let ctx = unsafe { &*(user_data as *const CaptureCallbackCtx) };
    if status != 0 {
        if !retained_pixel_buffer.is_null() {
            unsafe { kettu_rd_macos_pixel_buffer_release(retained_pixel_buffer) };
        }
        ctx.interrupted.close();
        return;
    }
    if retained_pixel_buffer.is_null() || width == 0 || height == 0 {
        if !retained_pixel_buffer.is_null() {
            unsafe { kettu_rd_macos_pixel_buffer_release(retained_pixel_buffer) };
        }
        return;
    }
    let pb = unsafe { RetainedPixelBuffer::from_retained(retained_pixel_buffer, height) };
    let dirty_hint = match dirty_state {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let frame = Arc::new(CapturedFrame {
        display_id: ctx.display_id,
        backing: FrameBacking::MacPixelBuffer(pb),
        width,
        height,
        timestamp_us,
        cursor_included,
        dirty_hint,
        captured_at: Instant::now(),
    });
    // Bounded channel: dropping when full releases `RetainedPixelBuffer` automatically via Drop (`CFRelease`).
    let _ = ctx.tx.try_send(CaptureEvent::Frame(frame));
}

impl CaptureStream for MacOsCaptureStream {
    fn reconfigure(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
    ) -> Result<(), String> {
        self.cursor_enabled.store(local_cursor, Ordering::Relaxed);
        let shows_cursor = !local_cursor;
        let ok = unsafe {
            kettu_rd_macos_capture_reconfigure(
                self.handle,
                width,
                height,
                fps,
                shows_cursor,
            )
        };
        if ok {
            Ok(())
        } else {
            Err("ScreenCaptureKit reconfigure failed".into())
        }
    }
}

impl Drop for MacOsCaptureStream {
    fn drop(&mut self) {
        self.cursor_stop.store(true, Ordering::SeqCst);
        if !self.handle.is_null() {
            unsafe { kettu_rd_macos_capture_destroy(self.handle) };
            self.handle = std::ptr::null_mut();
        }
        if !self.ctx_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.ctx_ptr)) };
            self.ctx_ptr = std::ptr::null_mut();
        }
    }
}

/// Production macOS backend.
pub struct MacOsBackend {
    input: Mutex<MacInput>,
    hardware_encoder_available: bool,
}

impl MacOsBackend {
    pub fn new() -> Self {
        let hw_probe = VideoToolboxH264Encoder::new(640, 360, 30, 1_000_000, None)
            .map(|enc| enc.is_hardware())
            .unwrap_or(false);
        Self {
            input: Mutex::new(MacInput::default()),
            hardware_encoder_available: hw_probe,
        }
    }

    fn input(&self) -> MutexGuard<'_, MacInput> {
        self.input.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The button a pointer move drags with, or -1.
    fn dragging_button(&self) -> i32 {
        self.input()
            .held_button()
            .map_or(-1, |button| i32::from(button_index(button)))
    }

    fn move_pointer(&self, display_id: u32, x: f64, y: f64) {
        unsafe { kettu_rd_macos_mouse_move(display_id, x, y, self.dragging_button()) };
    }
}

fn button_index(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn post_zoom(phase: i64, amount: f64) -> bool {
    unsafe { kettu_rd_macos_zoom(phase, amount) }
}

fn post_keys(events: &[MacKeyEvent]) {
    for event in events {
        unsafe { kettu_rd_macos_key(event.keycode, !event.is_up, event.flags) };
    }
}

fn shape_from_u8(v: u8) -> CursorShape {
    match v {
        1 => CursorShape::Ibeam,
        2 => CursorShape::PointingHand,
        3 => CursorShape::Crosshair,
        4 => CursorShape::ResizeHorizontal,
        5 => CursorShape::ResizeVertical,
        _ => CursorShape::Arrow,
    }
}

extern "C" fn accept_cursor_png(
    context: *mut c_void,
    width: u8,
    height: u8,
    hot_x: u8,
    hot_y: u8,
    bytes: *const u8,
    len: usize,
) -> bool {
    // The bridge lends the bytes and calls back synchronously before the query returns.
    let out = unsafe { &mut *context.cast::<Option<Arc<CursorImage>>>() };
    let png = unsafe { std::slice::from_raw_parts(bytes, len) };
    *out = CursorImage::from_png(width, height, hot_x, hot_y, png);
    out.is_some()
}

fn query_macos_cursor(display_id: u32, images: bool) -> CursorState {
    // Both the capture and input threads can poll. Each keeps the last bridge revision
    // for which it has already accepted (or rejected) an image.
    thread_local! {
        static LAST_IMAGE: std::cell::RefCell<(u64, Option<Arc<CursorImage>>)> =
            const { std::cell::RefCell::new((0, None)) };
    }
    LAST_IMAGE.with_borrow_mut(|last| {
        let mut x = 0.0;
        let mut y = 0.0;
        let mut visible = true;
        let mut shape = 0u8;
        let mut image: Option<Arc<CursorImage>> = None;
        let revision = unsafe {
            kettu_rd_macos_cursor_state(
                display_id,
                &mut x,
                &mut y,
                &mut visible,
                &mut shape,
                last.0,
                std::ptr::from_mut(&mut image).cast(),
                if images { Some(accept_cursor_png) } else { None },
            )
        };
        if revision != last.0 {
            *last = (revision, image);
        }
        CursorState {
            x,
            y,
            visible,
            shape: shape_from_u8(shape),
            image: last.1.clone(),
        }
    })
}

// One receiver for the lifetime of the helper. Never block the tap or AppKit on stdout.
static COVER_EVENTS: std::sync::OnceLock<mpsc::UnboundedSender<PluginStdioMessage>> =
    std::sync::OnceLock::new();

extern "C" fn cover_event(line: *const c_char) {
    if let Some(tx) = COVER_EVENTS.get() {
        let data = unsafe { CStr::from_ptr(line) }.to_bytes();
        if let Ok(event) = serde_json::from_slice(data) {
            let _ = tx.send(event);
        }
    }
}

fn apply_cover(request: Option<&CStr>) -> super::CoverResult {
    let json = request.map_or(std::ptr::null(), CStr::as_ptr);
    let result = unsafe { kettu_rd_macos_cover(json, cover_event) };
    if result.is_null() {
        return Default::default();
    }
    let bytes = unsafe { CStr::from_ptr(result) }.to_bytes();
    let status = serde_json::from_slice(bytes).unwrap_or_default();
    unsafe { kettu_rd_macos_free_string(result) };
    status
}

fn native_settings(request: &CoverRequest) -> serde_json::Value {
    let shortcuts: Vec<_> = request
        .pass_keys
        .iter()
        .filter_map(|key| {
            let code = w3c_code_to_macos_keycode(&key.code)?;
            let flags = key.modifiers.iter().fold(0, |flags, modifier| {
                flags
                    | match modifier {
                        ModifierKey::Meta | ModifierKey::Primary => MAC_FLAG_COMMAND,
                        ModifierKey::Ctrl => MAC_FLAG_CONTROL,
                        ModifierKey::Alt => MAC_FLAG_ALTERNATE,
                        ModifierKey::Shift => MAC_FLAG_SHIFT,
                    }
            });
            Some(serde_json::json!({ "code": code, "flags": flags }))
        })
        .collect();
    serde_json::json!({
        "image": request.image,
        "clock": request.clock,
        "hint": request.hint,
        "passRects": request.pass_rects,
        "shortcuts": shortcuts,
    })
}

impl PlatformBackend for MacOsBackend {
    fn subscribe_cover_events(&self, tx: mpsc::UnboundedSender<PluginStdioMessage>) {
        let _ = COVER_EVENTS.set(tx);
    }

    fn cover_screen(&self, request: &CoverRequest) -> super::CoverResult {
        let json = CString::new(native_settings(request).to_string()).expect("JSON escapes NUL");
        apply_cover(Some(&json))
    }

    fn uncover_screen(&self) -> super::CoverResult {
        apply_cover(None)
    }

    fn lock_screen(&self) {
        unsafe { kettu_rd_macos_lock_screen() }
    }

    fn lock_confirmed(&self) -> bool {
        unsafe { kettu_rd_macos_is_locked() }
    }

    fn platform_name(&self) -> &'static str {
        "darwin"
    }

    fn hardware_encoder_available(&self) -> bool {
        self.hardware_encoder_available
    }

    fn probe_permissions(&self) -> PermissionsState {
        PermissionsState {
            screen_recording: unsafe { kettu_rd_macos_check_screen_recording() },
            accessibility: unsafe { kettu_rd_macos_check_accessibility() },
        }
    }

    fn request_permission(&self, permission: PermissionKind) -> (bool, PermissionsState) {
        let ok = match permission {
            PermissionKind::ScreenRecording => unsafe { kettu_rd_macos_request_screen_recording() },
            PermissionKind::Accessibility => unsafe { kettu_rd_macos_request_accessibility() },
        };
        (ok, self.probe_permissions())
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        let ptr = unsafe { kettu_rd_macos_list_displays() };
        if ptr.is_null() {
            return Vec::new();
        }
        let json = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
        unsafe { kettu_rd_macos_free_string(ptr) };
        serde_json::from_str(&json).unwrap_or_default()
    }

    fn start_capture(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
        cursor_images: bool,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        let target = CaptureTarget {
            display_id,
            width,
            height,
            fps,
            local_cursor,
            cursor_images,
        };
        let state = unsafe { kettu_rd_macos_capture_state(display_id) };
        self.start_checked_capture(target, state, Arc::new(tokio::sync::Semaphore::new(0)))
    }

    fn capture_state(&self, display_id: u32) -> Option<u64> {
        Some(unsafe { kettu_rd_macos_capture_state(display_id) })
    }

    fn start_checked_capture(
        &self,
        target: CaptureTarget,
        state: u64,
        interrupted: Arc<tokio::sync::Semaphore>,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        let CaptureTarget {
            display_id,
            width,
            height,
            fps,
            local_cursor,
            cursor_images,
        } = target;
        if !unsafe { kettu_rd_macos_check_screen_recording() } {
            return Err("Screen Recording permission not granted".into());
        }
        let (tx, rx) = mpsc::channel(4);
        let cursor_tx = tx.clone();
        let ctx_ptr = Box::into_raw(Box::new(CaptureCallbackCtx {
            display_id,
            tx,
            interrupted,
        }));
        let shows_cursor = !local_cursor;
        let handle = unsafe {
            kettu_rd_macos_capture_create(
                display_id,
                width,
                height,
                fps,
                shows_cursor,
                capture_trampoline,
                ctx_ptr.cast(),
                state,
            )
        };
        if handle.is_null() {
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            return Err("Failed to start ScreenCaptureKit capture stream".into());
        }

        let cursor_stop = Arc::new(AtomicBool::new(false));
        let cursor_enabled = Arc::new(AtomicBool::new(local_cursor));

        // Lightweight cursor monitor emitting deduplicated `cursor.state` updates when
        // local-cursor mode (`showsCursor = false`) is active, even when screen pixels are idle.
        let stop_bg = Arc::clone(&cursor_stop);
        let en_bg = Arc::clone(&cursor_enabled);
        let _ = std::thread::Builder::new()
            .name("yuyu-rd-macos-cursor".into())
            .spawn(move || {
                let mut last = None;
                while !stop_bg.load(Ordering::Relaxed) {
                    if en_bg.load(Ordering::Relaxed) {
                        let cursor = query_macos_cursor(display_id, cursor_images);
                        let key = cursor.key();
                        if last != Some(key) {
                            match cursor_tx.try_send(CaptureEvent::CursorState(cursor)) {
                                Ok(()) => last = Some(key),
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                                Err(mpsc::error::TrySendError::Full(_)) => {}
                            }
                        }
                    } else {
                        last = None;
                    }
                    std::thread::sleep(Duration::from_millis(16));
                }
            });

        Ok((
            Box::new(MacOsCaptureStream {
                handle,
                ctx_ptr,
                cursor_stop,
                cursor_enabled,
            }),
            rx,
        ))
    }

    fn create_h264_encoder(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        async_output_tx: Option<mpsc::UnboundedSender<AsyncEncodedOutput>>,
    ) -> Option<Box<dyn VideoEncoder>> {
        VideoToolboxH264Encoder::new(width, height, fps, bitrate_bps, async_output_tx)
            .map(|enc| Box::new(enc) as Box<dyn VideoEncoder>)
    }

    fn encode_jpeg_fast(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        quality: u8,
    ) -> Option<Vec<u8>> {
        encode_jpeg_imageio(bgra, width, height, stride, quality)
    }

    fn cursor_state(&self, display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
        let state = query_macos_cursor(display_id, false);
        Some((state.x, state.y, state.visible, state.shape))
    }

    fn release_all_inputs(&self) {
        let (keys, buttons) = self.input().release_all(post_zoom);
        post_keys(&keys);
        for button in buttons {
            // Up, where the pointer is.
            unsafe {
                kettu_rd_macos_mouse_button(0, button_index(button), 1, false, 0.0, 0.0, 0, 1);
            }
        }
    }

    fn inject_input(
        &self,
        display_id: u32,
        event: &RemoteDesktopInputEvent,
        map_primary_modifier: bool,
        cursor_images: bool,
    ) -> InputResult {
        if !unsafe { kettu_rd_macos_check_accessibility() } {
            return InputResult::PermissionDenied("Accessibility permission not granted".into());
        }
        match event {
            RemoteDesktopInputEvent::MouseMove { x, y } => {
                self.move_pointer(display_id, *x, *y);
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::MouseMoveRel { dx, dy } => {
                let drag = self.dragging_button();
                let mut nx = 0.0;
                let mut ny = 0.0;
                if unsafe {
                    kettu_rd_macos_mouse_move_rel(display_id, *dx, *dy, drag, &mut nx, &mut ny)
                } {
                    let cursor = query_macos_cursor(display_id, cursor_images);
                    InputResult::Ok(Some(CursorState { x: nx, y: ny, ..cursor }))
                } else {
                    InputResult::Ok(None)
                }
            }
            RemoteDesktopInputEvent::MouseButton {
                button,
                action,
                x,
                y,
                modifiers,
                clicks,
            } => {
                let act_u8: u8 = match action {
                    MouseButtonAction::Down => 0,
                    MouseButtonAction::Up => 1,
                    MouseButtonAction::Click => 2,
                    MouseButtonAction::DoubleClick => 3,
                };
                let plan = self.input().mouse_button(
                    *button,
                    *action,
                    modifiers,
                    map_primary_modifier,
                    *clicks,
                );
                let has_pos = x.is_some() && y.is_some();
                let nx = x.unwrap_or(0.0).clamp(0.0, 1.0);
                let ny = y.unwrap_or(0.0).clamp(0.0, 1.0);
                post_keys(&plan.keys.before);
                let _ = unsafe {
                    kettu_rd_macos_mouse_button(
                        display_id,
                        button_index(*button),
                        act_u8,
                        has_pos,
                        nx,
                        ny,
                        plan.keys.flags,
                        plan.click_state,
                    )
                };
                post_keys(&plan.keys.after);
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::Zoom { phase, amount, x, y } => {
                if let (Some(x), Some(y)) = (x, y) {
                    self.move_pointer(display_id, *x, *y);
                }
                self.input().zoom(*phase, *amount, post_zoom);
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::Wheel {
                delta_x,
                delta_y,
                x,
                y,
            } => {
                if let (Some(x), Some(y)) = (x, y) {
                    self.move_pointer(display_id, *x, *y);
                }
                let (dx, dy) = self.input().wheel(*delta_x, *delta_y, Instant::now());
                if dx != 0 || dy != 0 {
                    unsafe { kettu_rd_macos_wheel(dx, dy) };
                }
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::Key {
                code,
                action,
                modifiers,
            } => {
                let events = self
                    .input()
                    .key(code, *action, modifiers, map_primary_modifier);
                post_keys(&events);
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::Text { text } => {
                let utf16: Vec<u16> = text.encode_utf16().collect();
                if !utf16.is_empty() {
                    let plan = self.input().text();
                    post_keys(&plan.before);
                    let _ = unsafe { kettu_rd_macos_text(utf16.as_ptr(), utf16.len(), plan.flags) };
                }
                InputResult::Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_protocol::parse_avcc_config;

    #[test]
    fn translates_cover_shortcuts_without_remapping_control() {
        let request = serde_json::from_value(serde_json::json!({
            "on": true,
            "passKeys": [
                {"code":"Period","modifiers":["ctrl","alt","meta"]},
                {"code":"Unknown"},
                {"code":"KeyA","modifiers":["primary","shift"]}
            ]
        }))
        .unwrap();
        assert_eq!(
            native_settings(&request)["shortcuts"],
            serde_json::json!([
                {"code":47, "flags": MAC_FLAG_CONTROL | MAC_FLAG_ALTERNATE | MAC_FLAG_COMMAND},
                {"code":0, "flags": MAC_FLAG_COMMAND | MAC_FLAG_SHIFT}
            ])
        );
    }

    #[test]
    fn side_buttons_keep_their_number_for_drags_and_releases() {
        let mut input = MacInput::default();
        for (button, number) in [(MouseButton::Back, 3), (MouseButton::Forward, 4)] {
            input.mouse_button(button, MouseButtonAction::Down, &[], false, None);
            assert_eq!(input.held_button().map(button_index), Some(number));
        }
        let (_, buttons) = input.release_all(|_, _| panic!("unexpected zoom"));
        assert_eq!(buttons.into_iter().map(button_index).collect::<Vec<_>>(), [4, 3]);
    }

    fn synthetic_bgra(w: u32, h: u32, tick: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                buf[off] = ((x + tick as usize * 13) % 256) as u8;
                buf[off + 1] = ((y + tick as usize * 5) % 256) as u8;
                buf[off + 2] = (((x ^ y) + tick as usize * 17) % 256) as u8;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn macos_videotoolbox_async_and_imageio_encode_smoke_test() {
        let w = 320u32;
        let h = 180u32;
        let stride = (w as usize) * 4;

        let backend = MacOsBackend::new();
        let _perms = backend.probe_permissions();
        let displays = backend.list_displays();
        for d in &displays {
            assert!(!d.name.trim().is_empty(), "display name must never be empty");
        }

        // 1. Sync-wrapper test over truly-async VideoToolbox (no VTCompressionSessionCompleteFrames!).
        if let Some(mut vt) = VideoToolboxH264Encoder::new(w, h, 30, 1_000_000, None) {
            let f1 = synthetic_bgra(w, h, 1);
            let e1 = vt
                .encode_bgra(&f1, w, h, stride, 1_000, true)
                .expect("VT keyframe")
                .expect("VT keyframe output");
            assert!(e1.is_keyframe);
            let avcc = e1.avcc_config.expect("VT avcC config");
            let parsed = parse_avcc_config(&avcc).expect("valid ISO 14496-15 avcC from VT");
            assert_eq!(parsed.length_size_bytes, 4);
            assert!(!parsed.sps_list.is_empty());
            assert!(!parsed.pps_list.is_empty());
            assert!(!e1.payload.is_empty());

            let first_nal_len = u32::from_be_bytes([
                e1.payload[0],
                e1.payload[1],
                e1.payload[2],
                e1.payload[3],
            ]) as usize;
            assert!(first_nal_len > 0 && 4 + first_nal_len <= e1.payload.len());

            vt.update_bitrate(600_000);
            let f2 = synthetic_bgra(w, h, 2);
            let e2 = vt
                .encode_bgra(&f2, w, h, stride, 34_333, false)
                .expect("VT delta")
                .expect("VT delta output");
            assert!(
                !e2.is_keyframe,
                "second VT frame should be delta (zero B-frames, no spurious IDR)"
            );
            assert!(!e2.payload.is_empty());

            // Quality refinement emits a crisp P-frame (not IDR).
            let e3 = vt
                .encode_bgra_with_options(
                    &f2,
                    w,
                    h,
                    stride,
                    350_000,
                    EncodeOptions {
                        force_keyframe: false,
                        quality_refine: true,
                    },
                )
                .expect("VT quality refine")
                .expect("VT quality refine output");
            assert!(!e3.is_keyframe);
        }

        // 2. Truly asynchronous channel sink test: submit 10 frames back-to-back spanning > 6s PTS
        //    and verify all arrive asynchronously with NO periodic 5-second IDR storm!
        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Some(mut vt_async) = VideoToolboxH264Encoder::new(w, h, 30, 1_000_000, Some(tx)) {
            for i in 0..10u64 {
                let frame = CapturedFrame::from_bgra(
                    1,
                    synthetic_bgra(w, h, i as u32 + 1),
                    w,
                    h,
                    stride,
                    (i + 1) * 800_000, // 0.8s apart -> spans 8.0 seconds (> old 5s periodic IDR!)
                    false,
                    Some(true),
                );
                let meta = FrameEncodeMeta {
                    width: w,
                    height: h,
                    display_index: 0,
                    timestamp_us: frame.timestamp_us,
                    cursor_included: false,
                    emit_config: i == 0,
                    is_refinement: false,
                    captured_at: Instant::now(),
                    encode_started_at: Instant::now(),
                };
                let res = vt_async
                    .submit_captured(
                        &frame,
                        EncodeOptions {
                            force_keyframe: i == 0,
                            quality_refine: false,
                        },
                        meta,
                    )
                    .expect("async VT submit");
                assert!(matches!(res, EncodeSubmitResult::SubmittedAsync));
            }

            let mut outputs = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while outputs.len() < 10 && Instant::now() < deadline {
                if let Ok(out) = rx.try_recv() {
                    outputs.push(out);
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert_eq!(outputs.len(), 10, "all 10 async VT frames must arrive");
            assert!(
                outputs[0].frame.as_ref().expect("frame 0 encoded").is_keyframe,
                "frame 0 must be IDR"
            );
            for (idx, out) in outputs.iter().enumerate().skip(1) {
                let frame = out.frame.as_ref().expect("delta frame encoded");
                assert!(
                    !frame.is_keyframe,
                    "frame {idx} at {:.1}s MUST NOT trigger a 5s periodic IDR",
                    out.meta.timestamp_us as f64 / 1_000_000.0
                );
            }
        }

        // 3. Test ImageIO JPEG encoder.
        let f3 = synthetic_bgra(w, h, 3);
        let jpg = encode_jpeg_imageio(&f3, w, h, stride, 75).expect("ImageIO JPEG");
        assert!(jpg.len() > 200);
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]);
    }

    /// As when the picture changes size or the viewer leaves: the encoder ends with frames still in it.
    #[test]
    fn macos_videotoolbox_ends_with_frames_in_flight() {
        let (w, h) = (1280u32, 720u32);
        let pictures: Vec<_> = (0..4).map(|tick| synthetic_bgra(w, h, tick)).collect();
        for _ in 0..10 {
            let (tx, _rx) = mpsc::unbounded_channel();
            let Some(mut vt) = VideoToolboxH264Encoder::new(w, h, 30, 1_000_000, Some(tx)) else {
                return;
            };
            for (i, picture) in pictures.iter().enumerate() {
                vt.encode_bgra(picture, w, h, w as usize * 4, (i as u64 + 1) * 33_333, i == 0)
                    .expect("async VT submit");
            }
            drop(vt);
        }
    }

    #[test]
    fn macos_videotoolbox_rapid_async_encode_and_immediate_drop_never_crashes() {
        use std::collections::HashSet;

        // Null-handle teardown must always be a safe no-op.
        unsafe {
            kettu_rd_macos_vt_destroy(std::ptr::null_mut());
            kettu_rd_macos_capture_destroy(std::ptr::null_mut());
        }

        // Stress-tests tearing down VTH264Encoder while async VideoToolbox frames are actively
        // in-flight on com.apple.coremedia.sharedRootQueue (reproduces KettuAI/plugins#70).
        let resolutions = [(640u32, 360u32), (1280u32, 720u32), (320u32, 180u32)];
        let frames_by_res: Vec<Vec<Arc<CapturedFrame>>> = resolutions
            .iter()
            .map(|&(w, h)| {
                let stride = (w as usize) * 4;
                (0..6u32)
                    .map(|tick| {
                        CapturedFrame::from_bgra(
                            1,
                            synthetic_bgra(w, h, tick + 1),
                            w,
                            h,
                            stride,
                            (tick as u64 + 1) * 33_333,
                            false,
                            Some(true),
                        )
                    })
                    .collect()
            })
            .collect();

        // 1. Sequential rapid create -> burst async submit -> immediate drop across resolutions.
        for cycle in 0..40usize {
            let res_idx = cycle % resolutions.len();
            let (w, h) = resolutions[res_idx];
            let (tx, mut rx) = mpsc::unbounded_channel();
            let Some(mut vt) = VideoToolboxH264Encoder::new(w, h, 60, 2_000_000, Some(tx)) else {
                continue;
            };

            let mut submitted_ts = HashSet::new();
            for (i, frame) in frames_by_res[res_idx].iter().enumerate() {
                if i == 2 {
                    vt.update_bitrate(1_000_000 + (cycle as u32 % 4) * 500_000);
                }
                let meta = FrameEncodeMeta {
                    width: w,
                    height: h,
                    display_index: 0,
                    timestamp_us: frame.timestamp_us,
                    cursor_included: false,
                    emit_config: i == 0,
                    is_refinement: false,
                    captured_at: Instant::now(),
                    encode_started_at: Instant::now(),
                };
                if vt
                    .submit_captured(
                        frame,
                        EncodeOptions {
                            force_keyframe: i == 0,
                            quality_refine: i == 4,
                        },
                        meta,
                    )
                    .is_ok()
                {
                    submitted_ts.insert(frame.timestamp_us);
                }
            }

            // Drop immediately without awaiting callbacks so VTCompressionSessionInvalidate races
            // directly against in-flight VideoToolbox background encoding threads.
            drop(vt);

            let mut received_ts = HashSet::new();
            let mut received_count = 0usize;
            while let Ok(out) = rx.try_recv() {
                received_count += 1;
                assert!(
                    received_ts.insert(out.meta.timestamp_us),
                    "cycle {cycle}: duplicate AsyncEncodedOutput for timestamp {}",
                    out.meta.timestamp_us
                );
            }
            assert_eq!(
                received_count,
                submitted_ts.len(),
                "cycle {cycle}: every submitted async frame must emit exactly one AsyncEncodedOutput so in_flight never leaks"
            );
            assert_eq!(received_ts, submitted_ts);
        }

        // 2. Concurrent multi-threaded create/encode/drop stress across shared CoreMedia queues.
        let mut handles = Vec::new();
        for worker in 0..4usize {
            let w = 640u32;
            let h = 360u32;
            let stride = (w as usize) * 4;
            let frames: Vec<Arc<CapturedFrame>> = (0..5u32)
                .map(|tick| {
                    CapturedFrame::from_bgra(
                        1,
                        synthetic_bgra(w, h, tick + worker as u32 * 10 + 1),
                        w,
                        h,
                        stride,
                        (tick as u64 + 1) * 33_333,
                        false,
                        Some(true),
                    )
                })
                .collect();
            handles.push(std::thread::spawn(move || {
                for cycle in 0..15usize {
                    let (tx, mut rx) = mpsc::unbounded_channel();
                    let Some(mut vt) =
                        VideoToolboxH264Encoder::new(w, h, 60, 1_500_000, Some(tx))
                    else {
                        continue;
                    };
                    let mut submitted_ts = HashSet::new();
                    for (i, frame) in frames.iter().enumerate() {
                        let meta = FrameEncodeMeta {
                            width: w,
                            height: h,
                            display_index: 0,
                            timestamp_us: frame.timestamp_us,
                            cursor_included: false,
                            emit_config: i == 0,
                            is_refinement: false,
                            captured_at: Instant::now(),
                            encode_started_at: Instant::now(),
                        };
                        if vt
                            .submit_captured(
                                frame,
                                EncodeOptions {
                                    force_keyframe: i == 0,
                                    quality_refine: false,
                                },
                                meta,
                            )
                            .is_ok()
                        {
                            submitted_ts.insert(frame.timestamp_us);
                        }
                    }
                    drop(vt);

                    let mut received_ts = HashSet::new();
                    let mut received_count = 0usize;
                    while let Ok(out) = rx.try_recv() {
                        received_count += 1;
                        assert!(
                            received_ts.insert(out.meta.timestamp_us),
                            "worker {worker} cycle {cycle}: duplicate AsyncEncodedOutput"
                        );
                    }
                    assert_eq!(
                        received_count,
                        submitted_ts.len(),
                        "worker {worker} cycle {cycle}: every submitted async frame must be accounted for on drop"
                    );
                    assert_eq!(received_ts, submitted_ts);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("concurrent VT teardown worker panicked");
        }

        // 3. Rapid sync-mode resolution recreate cycles (mimics display switch / ABR reconfigure).
        for &(w, h) in &resolutions {
            let stride = (w as usize) * 4;
            let f1 = synthetic_bgra(w, h, 1);
            let f2 = synthetic_bgra(w, h, 2);
            if let Some(mut vt) = VideoToolboxH264Encoder::new(w, h, 30, 1_200_000, None) {
                let key = vt
                    .encode_bgra(&f1, w, h, stride, 1_000, true)
                    .expect("sync keyframe")
                    .expect("sync keyframe output");
                assert!(key.is_keyframe);
                vt.update_bitrate(800_000);
                let delta = vt
                    .encode_bgra(&f2, w, h, stride, 34_333, false)
                    .expect("sync delta")
                    .expect("sync delta output");
                assert!(!delta.is_keyframe);
                drop(vt);
            }
        }

        // Brief settle window ensuring no stray async callback accesses freed Rust contexts.
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn stream_interruption_survives_a_full_picture_queue() {
    let (tx, mut rx) = mpsc::channel(1);
    tx.try_send(CaptureEvent::Blocked).unwrap();
    let interrupted = Arc::new(tokio::sync::Semaphore::new(0));
    let mut ctx = CaptureCallbackCtx {
        display_id: 7,
        tx,
        interrupted: interrupted.clone(),
    };
    capture_trampoline(
        std::ptr::addr_of_mut!(ctx).cast(),
        std::ptr::null_mut(),
        0,
        0,
        0,
        0,
        false,
        -1,
    );
    assert!(interrupted.is_closed());
    assert!(matches!(rx.try_recv(), Ok(CaptureEvent::Blocked)));
    assert!(rx.try_recv().is_err());
}
