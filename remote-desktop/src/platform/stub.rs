//! Fallback stub backend for unsupported operating systems (used for cross-platform compilation).

#![cfg(not(any(target_os = "macos", target_os = "windows")))]

use crate::platform::{CaptureEvent, CaptureStream, InputResult, PlatformBackend};
use rd_protocol::{
    CursorShape, DisplayInfo, PermissionKind, PermissionsState, RemoteDesktopInputEvent,
};
use tokio::sync::mpsc;

pub struct StubBackend;

impl StubBackend {
    pub fn new() -> Self {
        Self
    }
}

impl PlatformBackend for StubBackend {
    fn platform_name(&self) -> &'static str {
        std::env::consts::OS
    }

    fn hardware_encoder_available(&self) -> bool {
        false
    }

    fn probe_permissions(&self) -> PermissionsState {
        PermissionsState::default()
    }

    fn request_permission(&self, _permission: PermissionKind) -> (bool, PermissionsState) {
        (false, PermissionsState::default())
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }

    fn start_capture(
        &self,
        _display_id: u32,
        _width: u32,
        _height: u32,
        _fps: u32,
        _local_cursor: bool,
        _cursor_images: bool,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        Err("Native desktop capture is not supported on this platform yet".into())
    }

    fn cursor_state(&self, _display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
        None
    }

    fn release_all_inputs(&self) {}

    fn inject_input(
        &self,
        _display_id: u32,
        _event: &RemoteDesktopInputEvent,
        _map_primary_modifier: bool,
        _cursor_images: bool,
    ) -> InputResult {
        InputResult::PermissionDenied("Input injection is not supported on this platform".into())
    }
}
