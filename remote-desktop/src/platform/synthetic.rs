//! Deterministic synthetic test-frame backend activated ONLY by the internal CI test flag
//! (`--synthetic-test-source` / `KETTU_RD_SYNTHETIC_SOURCE=1`) so headless CI runners without
//! OS Screen Recording TCC grants can verify real H.264 `avcC` + IDR + delta + JPEG streaming
//! and input/cursor handling end-to-end.

use crate::platform::{
    capture_clock_us, CaptureEvent, CaptureStream, CapturedFrame, InputResult, PlatformBackend,
};
use rd_protocol::{
    CursorShape, DisplayInfo, PermissionKind, PermissionsState, RemoteDesktopInputEvent,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

struct SyntheticConfig {
    width: u32,
    height: u32,
    fps: u32,
    local_cursor: bool,
}

struct SyntheticCaptureStream {
    stop: Arc<AtomicBool>,
    cfg: Arc<Mutex<SyntheticConfig>>,
}

impl CaptureStream for SyntheticCaptureStream {
    fn reconfigure(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
    ) -> Result<(), String> {
        let mut guard = self.cfg.lock().unwrap_or_else(|e| e.into_inner());
        guard.width = (width & !1).max(16);
        guard.height = (height & !1).max(16);
        guard.fps = fps.clamp(1, 60);
        guard.local_cursor = local_cursor;
        Ok(())
    }
}

impl Drop for SyntheticCaptureStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Deterministic animated BGRA source + virtual cursor/input sink for headless CI integration tests.
pub struct SyntheticTestBackend {
    #[cfg(test)]
    pub(crate) cover_calls: Arc<Mutex<Vec<&'static str>>>,
    #[cfg(test)]
    pub(crate) partial_cover: Option<usize>,
    #[cfg(test)]
    pub(crate) cover_recovery: Option<rd_protocol::stdio::CoverState>,
    #[cfg(test)]
    pub(crate) before_call: Option<fn(&str)>,
    #[cfg(all(test, not(target_os = "windows")))]
    pub(crate) lock_confirmed: bool,
    #[cfg(test)]
    pub(crate) lock_delay: Mutex<Duration>,
    cursor: Arc<Mutex<(f64, f64)>>,
    injected_count: Arc<Mutex<u64>>,
}

impl SyntheticTestBackend {
    pub fn new() -> Self {
        Self {
            #[cfg(test)]
            cover_calls: Arc::default(),
            #[cfg(test)]
            partial_cover: None,
            #[cfg(test)]
            cover_recovery: None,
            #[cfg(test)]
            before_call: None,
            #[cfg(all(test, not(target_os = "windows")))]
            lock_confirmed: false,
            #[cfg(test)]
            lock_delay: Mutex::default(),
            cursor: Arc::new(Mutex::new((0.5, 0.5))),
            injected_count: Arc::new(Mutex::new(0)),
        }
    }
}

impl PlatformBackend for SyntheticTestBackend {
    #[cfg(test)]
    fn subscribe_cover_events(&self, tx: mpsc::UnboundedSender<rd_protocol::PluginStdioMessage>) {
        // The host can drain this notification only after sending the first cover reply.
        if let Some(state) = self.cover_recovery.clone() {
            tx.send(rd_protocol::PluginStdioMessage::RdCoverState { state })
                .unwrap();
        }
    }

    fn cover_screen(&self, _: &rd_protocol::stdio::CoverRequest) -> super::CoverResult {
        #[cfg(test)]
        if let Some(hook) = self.before_call {
            hook("cover");
        }
        #[cfg(test)]
        self.cover_calls.lock().unwrap().push("cover");
        #[cfg(test)]
        let ok = self.partial_cover != Some(self.cover_calls.lock().unwrap().len());
        #[cfg(not(test))]
        let ok = true;
        let displays = self.list_displays().iter().map(|d| d.id).collect();
        #[cfg(test)]
        let displays = if ok { displays } else { vec![1] };
        super::CoverResult {
            state: rd_protocol::stdio::CoverState {
                ok,
                displays,
                input_blocked: true,
            },
            image_failed: false,
        }
    }

    fn uncover_screen(&self) -> super::CoverResult {
        #[cfg(test)]
        if let Some(hook) = self.before_call {
            hook("uncover");
        }
        #[cfg(test)]
        self.cover_calls.lock().unwrap().push("uncover");
        let mut result = super::CoverResult::default();
        result.state.ok = true;
        result
    }

    fn lock_screen(&self) {
        #[cfg(test)]
        {
            self.cover_calls.lock().unwrap().push("lock");
            std::thread::sleep(*self.lock_delay.lock().unwrap());
            self.cover_calls.lock().unwrap().push("locked");
        }
    }

    #[cfg(all(test, not(target_os = "windows")))]
    fn lock_confirmed(&self) -> bool {
        self.lock_confirmed
    }

    fn platform_name(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "darwin"
        }
        #[cfg(target_os = "windows")]
        {
            "win32"
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            "linux"
        }
    }

    fn hardware_encoder_available(&self) -> bool {
        false
    }

    fn probe_permissions(&self) -> PermissionsState {
        PermissionsState {
            screen_recording: true,
            accessibility: true,
        }
    }

    fn request_permission(&self, _permission: PermissionKind) -> (bool, PermissionsState) {
        (true, self.probe_permissions())
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        #[cfg(test)]
        if let Some(hook) = self.before_call {
            hook("list");
        }
        vec![
            DisplayInfo {
                id: 1,
                index: 0,
                name: "Synthetic Primary Display".into(),
                width: 1280,
                height: 720,
                scale_factor: 2.0,
                primary: true,
            },
            DisplayInfo {
                id: 2,
                index: 1,
                name: "Synthetic Secondary Display".into(),
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: false,
            },
        ]
    }

    fn start_capture(
        &self,
        display_id: u32,
        width: u32,
        height: u32,
        fps: u32,
        local_cursor: bool,
        _cursor_images: bool,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = Arc::new(Mutex::new(SyntheticConfig {
            width: (width & !1).max(16),
            height: (height & !1).max(16),
            fps: fps.clamp(1, 60),
            local_cursor,
        }));
        let (tx, rx) = mpsc::channel(2);

        let stop_bg = Arc::clone(&stop);
        let cfg_bg = Arc::clone(&cfg);
        std::thread::Builder::new()
            .name("yuyu-rd-synthetic".into())
            .spawn(move || {
                let mut tick: u32 = 0;
                while !stop_bg.load(Ordering::Relaxed) {
                    let (w, h, fps_now, local_cur) = {
                        let c = cfg_bg.lock().unwrap_or_else(|e| e.into_inner());
                        (c.width, c.height, c.fps, c.local_cursor)
                    };
                    let stride = (w as usize) * 4;
                    let mut data = vec![0u8; stride * (h as usize)];
                    draw_synthetic_frame(&mut data, w as usize, h as usize, display_id, tick);
                    tick = tick.wrapping_add(1);

                    let ts_us = capture_clock_us();
                    let frame = CapturedFrame::from_bgra(
                        display_id,
                        data,
                        w,
                        h,
                        stride,
                        ts_us,
                        !local_cur,
                        None,
                    );
                    let _ = tx.try_send(CaptureEvent::Frame(frame));

                    let sleep_ms = (1000 / fps_now.max(1) as u64).max(16);
                    std::thread::sleep(Duration::from_millis(sleep_ms));
                }
            })
            .map_err(|e| format!("failed to spawn synthetic capture thread: {e}"))?;

        Ok((Box::new(SyntheticCaptureStream { stop, cfg }), rx))
    }

    fn cursor_state(&self, _display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
        let (x, y) = *self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        Some((x, y, true, CursorShape::Arrow))
    }

    fn release_all_inputs(&self) {}

    fn inject_input(
        &self,
        _display_id: u32,
        event: &RemoteDesktopInputEvent,
        _map_primary_modifier: bool,
        _cursor_images: bool,
    ) -> InputResult {
        {
            let mut cnt = self.injected_count.lock().unwrap_or_else(|e| e.into_inner());
            *cnt += 1;
        }
        match event {
            RemoteDesktopInputEvent::MouseMove { x, y } => {
                let mut c = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
                c.0 = x.clamp(0.0, 1.0);
                c.1 = y.clamp(0.0, 1.0);
                InputResult::Ok(None)
            }
            RemoteDesktopInputEvent::MouseMoveRel { dx, dy } => {
                let mut c = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
                c.0 = (c.0 + dx / 1280.0).clamp(0.0, 1.0);
                c.1 = (c.1 + dy / 720.0).clamp(0.0, 1.0);
                InputResult::Ok(Some(crate::cursor::CursorState {
                    x: c.0,
                    y: c.1,
                    visible: true,
                    shape: CursorShape::Arrow,
                    image: None,
                }))
            }
            _ => InputResult::Ok(None),
        }
    }
}

fn draw_synthetic_frame(buf: &mut [u8], w: usize, h: usize, display_id: u32, tick: u32) {
    let base_r: u8 = if display_id == 1 { 28 } else { 42 };
    let base_g: u8 = if display_id == 1 { 34 } else { 26 };
    let base_b: u8 = if display_id == 1 { 48 } else { 62 };

    // Fill background gradient.
    for y in 0..h {
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        let gy = ((y * 80) / h.max(1)) as u8;
        for x in 0..w {
            let off = x * 4;
            let gx = ((x * 60) / w.max(1)) as u8;
            row[off] = base_b.saturating_add(gx);
            row[off + 1] = base_g.saturating_add(gy);
            row[off + 2] = base_r.saturating_add((gx / 2).saturating_add(gy / 2));
            row[off + 3] = 255;
        }
    }

    // Draw an animated moving fox-orange marker block so consecutive frames are dirty and test
    // real H.264 motion vectors & delta compression.
    let box_w = (w / 10).max(16);
    let box_h = (h / 10).max(16);
    let bx = ((tick as usize) * 19) % w.saturating_sub(box_w).max(1);
    let by = ((tick as usize) * 11) % h.saturating_sub(box_h).max(1);
    for y in by..(by + box_h).min(h) {
        let row = &mut buf[y * w * 4..(y + 1) * w * 4];
        for x in bx..(bx + box_w).min(w) {
            let off = x * 4;
            row[off] = 0x1B; // B
            row[off + 1] = 0x58; // G
            row[off + 2] = 0xF2; // R (#F2581B)
            row[off + 3] = 255;
        }
    }
}
