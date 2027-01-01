//! Platform backend abstraction unifying macOS (ScreenCaptureKit + async VideoToolbox + CGEvent),
//! Windows (DXGI Output Duplication + Media Foundation hardware H.264 + SendInput), and the
//! internal synthetic test source.

pub mod synthetic;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "windows")]
mod windows_saver;

#[cfg(any(target_os = "windows", test))]
mod windows_cursor;

#[cfg(any(target_os = "windows", test))]
mod windows_cover_rules;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub mod stub;

use crate::cursor::CursorState;
use crate::encoder::{AsyncEncodedOutput, VideoEncoder};
use crate::screen_saver::ScreenSaverState;
use crate::uipi::ForegroundAccess;
use rd_protocol::stdio::{CoverRequest, CoverState};
use rd_protocol::{
    CursorShape, DisplayInfo, PermissionKind, PermissionsState, RemoteDesktopInputEvent,
};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc;

/// Pixel backing storage for a captured frame.
#[derive(Debug)]
pub enum FrameBacking {
    /// CPU-accessible 32-bit BGRA pixel buffer.
    Bgra { data: Vec<u8>, stride: usize },
    /// Retained macOS `CVPixelBuffer` passed zero-copy from ScreenCaptureKit into VideoToolbox.
    #[cfg(target_os = "macos")]
    MacPixelBuffer(macos::RetainedPixelBuffer),
}

/// Captured desktop frame shared via `Arc` across capture, latest-frame cache, and encoder threads
/// with zero redundant full-frame copies.
#[derive(Debug)]
pub struct CapturedFrame {
    /// The display these pixels were captured from.
    pub display_id: u32,
    pub backing: FrameBacking,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub cursor_included: bool,
    /// Platform-supplied dirty hint (`Some(true)` if OS reported dirty rects / accumulated frames,
    /// `Some(false)` if OS reported no pixel changes, `None` when CPU fingerprint check is needed).
    pub dirty_hint: Option<bool>,
    /// Capture timestamp used for per-frame end-to-end pipeline timing metrics.
    pub captured_at: Instant,
}

impl CapturedFrame {
    #[allow(clippy::too_many_arguments)]
    pub fn from_bgra(
        display_id: u32,
        data: Vec<u8>,
        width: u32,
        height: u32,
        stride: usize,
        timestamp_us: u64,
        cursor_included: bool,
        dirty_hint: Option<bool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            display_id,
            backing: FrameBacking::Bgra { data, stride },
            width,
            height,
            timestamp_us,
            cursor_included,
            dirty_hint,
            captured_at: Instant::now(),
        })
    }

    /// Borrows read-only BGRA pixels and stride for software/JPEG encoding or fallback hashing.
    pub fn with_bgra<R>(&self, f: impl FnOnce(&[u8], usize) -> R) -> Option<R> {
        match &self.backing {
            FrameBacking::Bgra { data, stride } => Some(f(data, *stride)),
            #[cfg(target_os = "macos")]
            FrameBacking::MacPixelBuffer(pb) => pb.with_locked_bgra(f),
        }
    }
}

/// Asynchronous events emitted by an active display capture stream.
#[derive(Debug)]
pub enum CaptureEvent {
    Frame(Arc<CapturedFrame>),
    CursorState(CursorState),
    #[allow(dead_code)]
    PermissionLost(String),
    /// The desktop cannot be captured for now. Repeats about once a second until it can.
    #[allow(dead_code)]
    Blocked,
}

/// Microseconds on a clock all captures of this process share, for backends without one of their own.
#[allow(dead_code)]
pub fn capture_clock_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Handle to the running capture of one display. Dropping it stops capture and frees OS resources.
pub trait CaptureStream: Send {
    fn reconfigure(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
    ) -> Result<(), String>;
}

/// Outcome of injecting a remote input event into the host OS.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum InputResult {
    /// Event injected successfully, with optional updated normalized cursor state.
    Ok(Option<CursorState>),
    /// Event blocked by Windows UIPI against an elevated foreground process.
    UipiBlocked(String),
    /// Event skipped because OS accessibility permission is missing.
    PermissionDenied(String),
}

#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverResult {
    #[serde(flatten)]
    pub state: CoverState,
    pub image_failed: bool,
}

/// Cross-platform native remote desktop backend trait.
pub trait PlatformBackend: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn hardware_encoder_available(&self) -> bool;
    fn probe_permissions(&self) -> PermissionsState;
    fn request_permission(&self, permission: PermissionKind) -> (bool, PermissionsState);
    fn list_displays(&self) -> Vec<DisplayInfo>;

    fn subscribe_cover_events(&self, _tx: mpsc::UnboundedSender<rd_protocol::PluginStdioMessage>) {}

    fn cover_screen(&self, _request: &CoverRequest) -> CoverResult {
        CoverResult::default()
    }

    fn uncover_screen(&self) -> CoverResult {
        CoverResult::default()
    }

    fn lock_screen(&self) {}

    #[cfg(any(target_os = "macos", all(test, not(target_os = "windows"))))]
    fn lock_confirmed(&self) -> bool {
        false
    }

    /// A process-local source snapshot for backends that can validate capture transitions.
    fn capture_state(&self, _display_id: u32) -> Option<u64> {
        None
    }

    fn start_checked_capture(
        &self,
        target: crate::capture_feed::CaptureTarget,
        _state: u64,
        _interrupted: Arc<tokio::sync::Semaphore>,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        self.start_capture(
            target.display_id,
            target.width,
            target.height,
            target.fps,
            target.local_cursor,
            target.cursor_images,
        )
    }

    /// Captures `display_id` and no other display: an error when the OS does not offer it for now.
    fn start_capture(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
        cursor_images: bool,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String>;

    /// Creates a platform-native hardware H.264 encoder when available, or returns `None` to fall
    /// back to software OpenH264. When `async_output_tx` is provided, asynchronous hardware
    /// encoders (e.g., macOS VideoToolbox) deliver encoded frames directly into the sink without
    /// blocking the submit thread.
    fn create_h264_encoder(
        &self,
        _width: u32,
        _height: u32,
        _fps: u32,
        _bitrate_bps: u32,
        _async_output_tx: Option<mpsc::UnboundedSender<AsyncEncodedOutput>>,
    ) -> Option<Box<dyn VideoEncoder>> {
        None
    }

    /// Optional platform-accelerated JPEG encoder; returns `None` to use pure-Rust `jpeg-encoder`.
    fn encode_jpeg_fast(
        &self,
        _bgra: &[u8],
        _width: u32,
        _height: u32,
        _stride: usize,
        _quality: u8,
    ) -> Option<Vec<u8>> {
        None
    }

    #[allow(dead_code)]
    fn cursor_state(&self, display_id: u32) -> Option<(f64, f64, bool, CursorShape)>;

    fn inject_input(
        &self,
        display_id: u32,
        event: &RemoteDesktopInputEvent,
        map_primary_modifier: bool,
        cursor_images: bool,
    ) -> InputResult;

    /// Whether the foreground window takes injected input, for ending a `UipiBlocked` restriction.
    fn foreground_access(&self) -> ForegroundAccess {
        ForegroundAccess::Unknown
    }

    fn screen_saver_state(&self) -> ScreenSaverState {
        ScreenSaverState::NotRunning
    }

    /// Asks an unprotected screen saver to end by itself. Must check again that it is unprotected.
    fn close_screen_saver(&self) {}

    /// Releases any synthetic keys, modifiers, or mouse buttons currently held by remote input.
    /// Invoked on disconnect, mode change to read-only, viewer pause/blur, modifier-map change,
    /// explicit `input.releaseAll`, and process shutdown.
    fn release_all_inputs(&self);
}

/// Instantiates the active backend: synthetic test source only when explicitly opted in via the
/// internal test flag, otherwise the native OS backend.
pub fn create_backend(use_synthetic_test_source: bool) -> Arc<dyn PlatformBackend> {
    if use_synthetic_test_source {
        return Arc::new(synthetic::SyntheticTestBackend::new());
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsBackend::new())
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(stub::StubBackend::new())
    }
}
