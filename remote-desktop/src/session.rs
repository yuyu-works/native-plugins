//! Per-viewer session orchestrator pairing `rd/control` and `rd/video` Stream Bus channels:
//! - Dedicated high-priority input thread decoupled from video encoding and sending
//! - Dedicated off-Tokio encoder thread supporting both synchronous (OpenH264 / MF) and
//!   truly asynchronous (macOS VideoToolbox) hardware encoders
//! - Deadline scheduling (`next_due = max(next_due + frame_interval, now)`) with single-slot
//!   latest-frame overwrite and tail-frame flush timer
//! - ~300 ms static-frame low-QP P-frame refinement followed by 0 fps / 0 bytes idle
//! - Non-blocking bounded `try_send` for `video.ack` and graceful frame-only drop on credit timeout
//! - Zero-copy `Arc<CapturedFrame>` + `Bytes` outbound packet framing and per-frame telemetry

mod capture;
mod display_updates;
use display_updates::DisplayUpdates;

use crate::capture_feed::{CaptureFeed, CaptureTarget, FeedEvent};
use crate::cursor::CursorSender;
use crate::encoder::{
    encode_jpeg_software, resize_bgra_if_needed, AsyncEncodedOutput, EncodeOptions,
    EncodeSubmitResult, EncodedFrame, FrameEncodeMeta, OpenH264Encoder, VideoEncoder,
};
use crate::platform::{CapturedFrame, InputResult, PlatformBackend};
use crate::screen_saver::{ScreenSaverAction, ScreenSaverGuard, ScreenSaverState};
use crate::uipi::UipiNoticeTracker;
use rd_abr::{
    compute_target_dimensions_for_profile, AbrController, AckSample, FrameDecision, FrameDelta,
    FrameDirtyDetector, IdrReason,
};
use rd_ipc::{BusEvent, OpenPayload, StreamBusHandle, StreamSendError};
use rd_protocol::control::VideoRate;
use rd_protocol::{
    encode_control_message_bytes, encode_video_packet_bytes, ControlMessageDecoder, DisplayInfo,
    FrameKind, FrameTimingMetrics, HostControlMessage, NoticeCode, PluginControlMessage,
    QualityPreset, RemoteDesktopInputEvent, SessionMode, TransportHint, VideoCodec,
    VideoFrameHeader,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const CONTROL_RECV_WINDOW: u32 = 262_144;
const VIDEO_RECV_WINDOW: u32 = 1_048_576;
const CONTROL_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const VIDEO_CREDIT_TIMEOUT: Duration = Duration::from_millis(600);
const NOTICE_RATE_LIMIT: Duration = Duration::from_secs(3);
const STATIC_REFINE_DELAY: Duration = Duration::from_millis(300);
const STATS_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_ENCODER_IN_FLIGHT: u32 = 2;
/// Skipped control messages logged for each stream; a newer host may send one with every input.
const MAX_LOGGED_SKIPS: u32 = 8;

#[derive(Debug, Clone)]
struct StartParams {
    viewer_id: String,
    mode: SessionMode,
    quality: QualityPreset,
    codec: VideoCodec,
    display_index: u8,
    map_primary_modifier: bool,
    local_cursor: bool,
    cursor_images: bool,
    transport_hint: Option<TransportHint>,
}

#[derive(Debug)]
enum StreamRole {
    Control {
        viewer_key: String,
        decoder: ControlMessageDecoder,
        skipped: u32,
    },
    Video {
        viewer_key: String,
    },
}

/// Keep the same physical display through an index reshuffle. Both ends of
/// the command queue must make the same choice if that display disappears.
fn index_after_poll(displays: &[DisplayInfo], previous_id: Option<u32>) -> u8 {
    displays
        .iter()
        .find(|d| Some(d.id) == previous_id)
        .or_else(|| displays.first())
        .map_or(0, |d| d.index)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputRoute {
    generation: u64,
    display_id: u32,
    map_primary_modifier: bool,
}

struct InputRoutingState {
    stopped: bool,
    mode: SessionMode,
    map_primary_modifier: bool,
    generation: u64,
    // The host can select from a poll before it fits in the video queue.
    latest: Vec<DisplayInfo>,
    pending_display_id: Option<u32>,
    // List and selection at the tail of the FIFO, not necessarily on screen.
    displays: Vec<DisplayInfo>,
    active_display_index: u8,
    // Includes a command being applied. A -> B -> A must drain both switches.
    outstanding: usize,
    shown_id: Option<u32>,
    capture: Option<capture::CaptureGuard>,
}

impl InputRoutingState {
    fn new(
        mode: SessionMode,
        displays: Vec<DisplayInfo>,
        active_display_index: u8,
        map_primary_modifier: bool,
    ) -> Self {
        Self {
            mode,
            map_primary_modifier,
            stopped: false,
            generation: 0,
            latest: displays.clone(),
            pending_display_id: None,
            shown_id: None,
            capture: None,
            displays,
            active_display_index,
            outstanding: 0,
        }
    }

    fn active_display_id(&self) -> Option<u32> {
        self.displays
            .iter()
            .find(|d| d.index == self.active_display_index)
            .map(|d| d.id)
    }

    fn route(&self) -> Option<InputRoute> {
        if self.stopped
            || self.mode != SessionMode::Control
            || self.outstanding != 0
            || self.pending_display_id.is_some()
            || self.latest != self.displays
        {
            return None;
        }
        let display_id = self.shown_id?;
        (self.active_display_id() == Some(display_id)).then_some(InputRoute {
            generation: self.generation,
            display_id,
            map_primary_modifier: self.map_primary_modifier,
        })
    }

    fn invalidate(&mut self, input: &mpsc::Sender<InputTaskCommand>) {
        self.generation = self.generation.wrapping_add(1);
        // Wake an idle worker to release held keys/buttons. If full, the
        // next command already queued will do the same check.
        let _ = input.try_send(InputTaskCommand::CheckState);
    }

    fn flush_selection(&mut self, commands: &mpsc::Sender<SessionCommand>) {
        if self.latest != self.displays {
            return;
        }
        let Some(id) = self.pending_display_id else {
            return;
        };
        let Some(display) = self.displays.iter().find(|d| d.id == id) else {
            return;
        };
        if let Ok(slot) = commands.try_reserve() {
            self.pending_display_id = None;
            self.active_display_index = display.index;
            self.outstanding += 1;
            slot.send(SessionCommand::Control(
                HostControlMessage::SessionSelectDisplay {
                    display_index: display.index,
                },
            ));
        }
    }

    fn applied(&mut self) {
        self.outstanding -= 1;
        self.shown_id = None;
    }

    // A relative move can still elicit cursor feedback while initial video
    // credit is missing. Never inject it against an unconfirmed picture.
    fn initial_cursor_target(&self) -> Option<u32> {
        if self.stopped || self.mode != SessionMode::Control || self.generation != 0 {
            return None;
        }
        self.active_display_id()
    }
}

enum InputTaskCommand {
    #[cfg(test)]
    Barrier(oneshot::Sender<()>, std::sync::mpsc::Receiver<()>),
    Inject(InputRoute, RemoteDesktopInputEvent),
    ReportCursor,
    ReleaseAll,
    /// Recheck held inputs, shutdown and UIPI while no input arrives.
    CheckState,
}

enum SessionCommand {
    Control(HostControlMessage),
    DisplaysChanged(Vec<DisplayInfo>),
    Stop,
}

struct RunningViewer {
    cmd_tx: mpsc::Sender<SessionCommand>,
    ack_tx: mpsc::Sender<AckSample>,
    input_tx: mpsc::Sender<InputTaskCommand>,
    input_state: Arc<Mutex<InputRoutingState>>,
    control_stream_id: u32,
    video_stream_id: u32,
}

// Revoke before draining. A full queue already has a command to wake
// the worker, so closing one viewer never waits for another queue slot.
fn stop_input(state: &Mutex<InputRoutingState>, input_tx: &mpsc::Sender<InputTaskCommand>) {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    st.stopped = true;
    st.mode = SessionMode::View;
    let _ = input_tx.try_send(InputTaskCommand::CheckState);
}

impl RunningViewer {
    fn stop(&self) {
        stop_input(&self.input_state, &self.input_tx);
        let _ = self.cmd_tx.try_send(SessionCommand::Stop);
    }
}

struct PendingViewer {
    control_stream_id: Option<u32>,
    video_stream_id: Option<u32>,
    start_params: Option<StartParams>,
}

// Platform key and button tracking belongs to the desktop. Serialize handoff,
// injection and release, including cleanup by a worker that woke up late.
#[derive(Default)]
struct InputOwner {
    current: Option<(Arc<Mutex<InputRoutingState>>, u64)>,
}

impl InputOwner {
    fn release(&mut self, backend: &dyn PlatformBackend) {
        if self.current.take().is_some() {
            backend.release_all_inputs();
        }
    }

    fn owns(&self, viewer: &Arc<Mutex<InputRoutingState>>) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(owner, _)| Arc::ptr_eq(owner, viewer))
    }
}

/// Coordinates all concurrent viewer sessions over a single authenticated Stream Bus connection.
pub struct SessionManager {
    audio: Option<crate::audio::Capture>,
    backend: Arc<dyn PlatformBackend>,
    bus: StreamBusHandle,
    stream_roles: HashMap<u32, StreamRole>,
    pending: HashMap<String, PendingViewer>,
    running: HashMap<String, RunningViewer>,
    viewers: tokio::task::JoinSet<(String, u32, u32)>,
    input_owner: Arc<Mutex<InputOwner>>,
    fallback_viewer_seq: u64,
}

impl SessionManager {
    pub fn new(backend: Arc<dyn PlatformBackend>, bus: StreamBusHandle) -> Self {
        Self {
            backend,
            bus,
            audio: None,
            stream_roles: HashMap::new(),
            pending: HashMap::new(),
            running: HashMap::new(),
            viewers: tokio::task::JoinSet::new(),
            input_owner: Arc::default(),
            fallback_viewer_seq: 0,
        }
    }

    pub fn audio_signal(&self) -> Option<Arc<crate::mute::Signal>> {
        self.audio.as_ref().map(|audio| audio.signal.clone())
    }

    // Wake the manager even if the peer sends nothing after losing credit.
    pub async fn next_finished(&mut self) -> (String, u32, u32) {
        while let Some(result) = self.viewers.join_next().await {
            if let Ok(viewer) = result {
                return viewer;
            }
        }
        std::future::pending().await
    }

    pub async fn finish_viewer(&mut self, (key, control, video): (String, u32, u32)) {
        // A late completion may follow a peer close or a replacement session.
        if !self
            .running
            .get(&key)
            .is_some_and(|v| v.control_stream_id == control && v.video_stream_id == video)
        {
            return;
        }
        if let Some(viewer) = self.running.remove(&key) {
            viewer.stop();
        }
        for id in [control, video] {
            self.stream_roles.remove(&id);
            let _ = self.bus.end_stream(id).await;
        }
    }

    /// Processes a single Stream Bus event (`OPEN`, `DATA`, `END`, `CANCEL`, `Disconnected`).
    pub async fn handle_bus_event(&mut self, event: BusEvent) {
        match event {
            BusEvent::Open { stream_id, payload } => {
                self.handle_open(stream_id, payload).await;
            }
            BusEvent::Data { stream_id, data } => {
                self.handle_data(stream_id, &data).await;
            }
            BusEvent::End { stream_id } | BusEvent::Cancel { stream_id, .. } => {
                if stream_id == 0 {
                    self.disconnect_all().await;
                } else {
                    self.handle_stream_closed(stream_id).await;
                }
            }
            BusEvent::Disconnected { .. } => {
                self.disconnect_all().await;
            }
        }
    }

    /// Each poll retries missed list changes and selections independently for each viewer.
    pub async fn notify_displays_changed(&self, displays: &[DisplayInfo]) {
        for viewer in self.running.values() {
            let mut st = viewer.input_state.lock().unwrap_or_else(|e| e.into_inner());
            if viewer.cmd_tx.is_closed() {
                continue;
            }
            if st.latest != displays {
                st.invalidate(&viewer.input_tx);
                st.latest = displays.to_vec();
                // Forget a removed selection even if the list itself is
                // superseded before it can be queued.
                st.pending_display_id = st
                    .pending_display_id
                    .filter(|id| displays.iter().any(|d| d.id == *id));
            }
            if st.displays != displays {
                let Ok(slot) = viewer.cmd_tx.try_reserve() else {
                    continue;
                };
                st.active_display_index = index_after_poll(displays, st.active_display_id());
                st.displays = displays.to_vec();
                st.outstanding += 1;
                slot.send(SessionCommand::DisplaysChanged(displays.to_vec()));
            }
            st.flush_selection(&viewer.cmd_tx);
        }
    }

    /// Immediately stops all viewer capture streams and closes active Stream Bus streams.
    pub async fn disconnect_all(&mut self) {
        if let Some(audio) = self.audio.take() {
            let id = audio.id;
            drop(audio);
            let _ = self.bus.end_stream(id).await;
        }
        let running: Vec<(String, RunningViewer)> = self.running.drain().collect();
        for (_, viewer) in &running {
            viewer.stop();
        }
        for (_, viewer) in running {
            let _ = self.bus.end_stream(viewer.video_stream_id).await;
            let _ = self.bus.end_stream(viewer.control_stream_id).await;
        }
        let pending: Vec<(String, PendingViewer)> = self.pending.drain().collect();
        for (_, p) in pending {
            if let Some(sid) = p.video_stream_id {
                let _ = self.bus.end_stream(sid).await;
            }
            if let Some(sid) = p.control_stream_id {
                let _ = self.bus.end_stream(sid).await;
            }
        }
        self.stream_roles.clear();
        self.input_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(self.backend.as_ref());
    }

    async fn handle_open(&mut self, stream_id: u32, payload: OpenPayload) {
        let peer_window = payload.init_window.unwrap_or(524_288);
        let viewer_key = match payload.viewer_id() {
            Some(v) => v.to_string(),
            None => {
                self.fallback_viewer_seq += 1;
                format!("anon-{}", self.fallback_viewer_seq)
            }
        };

        match payload.channel.as_str() {
            "rd/audio" => {
                if !crate::audio::available()
                    || payload
                        .meta
                        .as_ref()
                        .and_then(|m| m.get("v"))
                        .and_then(|v| v.as_u64())
                        != Some(1)
                {
                    let _ = self
                        .bus
                        .reject_stream(stream_id, "audio_unsupported", "Unsupported audio")
                        .await;
                    return;
                }
                if self
                    .bus
                    .accept_stream(stream_id, peer_window, CONTROL_RECV_WINDOW)
                    .await
                    .is_err()
                {
                    return;
                }
                if let Some(old) = self.audio.take() {
                    let id = old.id;
                    drop(old);
                    let _ = self.bus.end_stream(id).await;
                }
                self.audio = Some(crate::audio::Capture::start(stream_id, self.bus.clone()));
            }
            "rd/control" => {
                if self
                    .bus
                    .accept_stream(stream_id, peer_window, CONTROL_RECV_WINDOW)
                    .await
                    .is_err()
                {
                    return;
                }
                self.stream_roles.insert(
                    stream_id,
                    StreamRole::Control {
                        viewer_key: viewer_key.clone(),
                        decoder: ControlMessageDecoder::new(),
                        skipped: 0,
                    },
                );
                let entry = self
                    .pending
                    .entry(viewer_key.clone())
                    .or_insert(PendingViewer {
                        control_stream_id: None,
                        video_stream_id: None,
                        start_params: None,
                    });
                entry.control_stream_id = Some(stream_id);
                self.try_launch_viewer(&viewer_key).await;
            }
            "rd/video" => {
                if self
                    .bus
                    .accept_stream(stream_id, peer_window, VIDEO_RECV_WINDOW)
                    .await
                    .is_err()
                {
                    return;
                }
                self.stream_roles.insert(
                    stream_id,
                    StreamRole::Video {
                        viewer_key: viewer_key.clone(),
                    },
                );
                let entry = self
                    .pending
                    .entry(viewer_key.clone())
                    .or_insert(PendingViewer {
                        control_stream_id: None,
                        video_stream_id: None,
                        start_params: None,
                    });
                entry.video_stream_id = Some(stream_id);
                self.try_launch_viewer(&viewer_key).await;
            }
            other => {
                let _ = self
                    .bus
                    .reject_stream(
                        stream_id,
                        "unknown_method",
                        &format!("Unsupported remote desktop channel: {other}"),
                    )
                    .await;
            }
        }
    }

    async fn handle_data(&mut self, stream_id: u32, data: &[u8]) {
        let byte_len = data.len() as u32;
        let _ = self.bus.report_consumed(stream_id, byte_len).await;

        let (viewer_key, messages) = match self.stream_roles.get_mut(&stream_id) {
            Some(StreamRole::Control {
                viewer_key,
                decoder,
                skipped,
            }) => match decoder.push_skipping::<HostControlMessage>(data, |kind, reason| {
                // Without its start a viewer would wait for ever, so it is told instead.
                if kind == "session.start" {
                    return false;
                }
                *skipped = skipped.saturating_add(1);
                if *skipped <= MAX_LOGGED_SKIPS {
                    let kind: String = kind.chars().take(64).collect();
                    let reason: String = reason.chars().take(200).collect();
                    eprintln!(
                        "[yuyu-remote-desktop] skipped control message {kind:?} on stream {stream_id}: {reason:?}"
                    );
                }
                true
            }) {
                Ok(msgs) => (viewer_key.clone(), msgs),
                Err(err) => {
                    eprintln!(
                        "[yuyu-remote-desktop] control decode error on stream {stream_id}: {err}"
                    );
                    let _ = self
                        .bus
                        .cancel_stream(
                            stream_id,
                            Some(rd_ipc::PortError::new("invalid_params", err.to_string())),
                        )
                        .await;
                    return;
                }
            },
            _ => return,
        };

        for msg in messages {
            self.dispatch_control_message(&viewer_key, stream_id, msg)
                .await;
        }
    }

    async fn dispatch_control_message(
        &mut self,
        viewer_key: &str,
        control_stream_id: u32,
        msg: HostControlMessage,
    ) {
        if let HostControlMessage::SessionStart {
            viewer_id,
            mode,
            quality,
            codec,
            display_index,
            map_primary_modifier,
            local_cursor,
            cursor_images,
            transport_hint,
        } = msg
        {
            if let Some(prev) = self.running.remove(viewer_key) {
                prev.stop();
            }
            let params = StartParams {
                viewer_id: viewer_id.clone(),
                mode,
                quality,
                codec,
                display_index,
                map_primary_modifier,
                local_cursor,
                cursor_images,
                transport_hint,
            };
            let entry = self
                .pending
                .entry(viewer_key.to_string())
                .or_insert(PendingViewer {
                    control_stream_id: Some(control_stream_id),
                    video_stream_id: None,
                    start_params: None,
                });
            entry.control_stream_id = Some(control_stream_id);
            entry.start_params = Some(params);

            if entry.video_stream_id.is_none() && viewer_id != viewer_key {
                if let Some(mut other) = self.pending.remove(&viewer_id) {
                    if let Some(vsid) = other.video_stream_id.take() {
                        if let Some(entry_ref) = self.pending.get_mut(viewer_key) {
                            entry_ref.video_stream_id = Some(vsid);
                        }
                        if let Some(StreamRole::Video { viewer_key: vk }) =
                            self.stream_roles.get_mut(&vsid)
                        {
                            *vk = viewer_key.to_string();
                        }
                    }
                }
            }
            self.try_launch_viewer(viewer_key).await;
            return;
        }

        let Some(running) = self.running.get(viewer_key) else {
            return;
        };

        match msg {
            // Fast path 1: Input events go STRAIGHT to the dedicated high-priority input thread,
            // NEVER waiting behind video encoding, video sends, or `cmd_tx`!
            HostControlMessage::Input { event } => {
                let route = running
                    .input_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .route();
                let Some(route) = route else {
                    if matches!(event, RemoteDesktopInputEvent::MouseMoveRel { .. }) {
                        let _ = running.input_tx.try_send(InputTaskCommand::ReportCursor);
                    }
                    return;
                };
                let coalesce = matches!(event, RemoteDesktopInputEvent::MouseMove { .. });
                let cmd = InputTaskCommand::Inject(route, event);
                if let Err(mpsc::error::TrySendError::Full(cmd)) = running.input_tx.try_send(cmd) {
                    if !coalesce {
                        let _ = running.input_tx.send(cmd).await;
                    }
                }
            }
            HostControlMessage::InputReleaseAll => {
                if running
                    .input_tx
                    .try_send(InputTaskCommand::ReleaseAll)
                    .is_err()
                {
                    let _ = running.input_tx.send(InputTaskCommand::ReleaseAll).await;
                }
            }
            // Fast path 2: `video.ack` uses non-blocking bounded `try_send` so stale ACKs drop
            // cleanly instead of ever blocking Stream Bus event dispatch!
            HostControlMessage::VideoAck {
                seq,
                decode_ms,
                recv_at_us,
                bytes,
            } => {
                let _ = running.ack_tx.try_send(AckSample {
                    seq,
                    decode_ms,
                    recv_at_us,
                    bytes,
                });
            }
            // Update shared input routing state synchronously BEFORE forwarding to the session
            // loop so mode/display/modifier transitions are strictly ordered with subsequent inputs.
            HostControlMessage::SessionSetMode { mode } => {
                {
                    let mut st = running
                        .input_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if st.mode != mode {
                        st.invalidate(&running.input_tx);
                        st.mode = mode;
                    }
                }
                let _ = running.cmd_tx.try_send(SessionCommand::Control(
                    HostControlMessage::SessionSetMode { mode },
                ));
            }
            HostControlMessage::SessionSelectDisplay { display_index } => {
                let mut st = running
                    .input_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let requested = st
                    .latest
                    .iter()
                    .find(|d| d.index == display_index)
                    .map(|d| d.id);
                if requested.is_some() || st.pending_display_id.is_some() {
                    st.invalidate(&running.input_tx);
                    st.pending_display_id = requested;
                    st.flush_selection(&running.cmd_tx);
                }
            }
            HostControlMessage::SessionSetModifierMap {
                map_primary_modifier,
            } => {
                {
                    let mut st = running
                        .input_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if st.map_primary_modifier != map_primary_modifier {
                        st.invalidate(&running.input_tx);
                        st.map_primary_modifier = map_primary_modifier;
                    }
                }
                let _ = running.cmd_tx.try_send(SessionCommand::Control(
                    HostControlMessage::SessionSetModifierMap {
                        map_primary_modifier,
                    },
                ));
            }
            HostControlMessage::VideoPause { paused } => {
                if paused
                    && running
                        .input_tx
                        .try_send(InputTaskCommand::ReleaseAll)
                        .is_err()
                {
                    let _ = running.input_tx.send(InputTaskCommand::ReleaseAll).await;
                }
                let msg = HostControlMessage::VideoPause { paused };
                if running
                    .cmd_tx
                    .try_send(SessionCommand::Control(msg.clone()))
                    .is_err()
                {
                    let _ = running.cmd_tx.send(SessionCommand::Control(msg)).await;
                }
            }
            other => {
                if running
                    .cmd_tx
                    .try_send(SessionCommand::Control(other.clone()))
                    .is_err()
                {
                    let _ = running.cmd_tx.send(SessionCommand::Control(other)).await;
                }
            }
        }
    }

    async fn try_launch_viewer(&mut self, viewer_key: &str) {
        let ready = self
            .pending
            .get(viewer_key)
            .map(|p| {
                p.control_stream_id.is_some()
                    && p.video_stream_id.is_some()
                    && p.start_params.is_some()
            })
            .unwrap_or(false);
        if !ready {
            return;
        }
        let Some(p) = self.pending.remove(viewer_key) else {
            return;
        };
        let control_stream_id = p.control_stream_id.unwrap();
        let video_stream_id = p.video_stream_id.unwrap();
        let start_params = p.start_params.unwrap();

        let displays = self.backend.list_displays();
        let active_display_index = displays
            .iter()
            .find(|d| d.index == start_params.display_index)
            .map(|d| d.index)
            .or_else(|| displays.first().map(|d| d.index))
            .unwrap_or(0);

        let input_state = Arc::new(Mutex::new(InputRoutingState::new(
            start_params.mode,
            displays.clone(),
            active_display_index,
            start_params.map_primary_modifier,
        )));

        // Dedicated non-blocking outbound control message channel so cursor/notice/stats never
        // wait behind video frames or block the dedicated OS input thread.
        let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<PluginControlMessage>(256);
        // Count complete display messages in FIFO order. Reserving a control
        // queue slot says nothing about the writer's remaining stream credit.
        let (capture_tx, capture_rx) = tokio::sync::watch::channel(());
        let (display_tx, display_rx) = tokio::sync::watch::channel(0u64);
        let (input_tx, input_rx) = mpsc::channel(512);
        let state_for_ctrl = input_state.clone();
        let input_for_ctrl = input_tx.clone();
        let bus_for_ctrl = self.bus.clone();
        tokio::spawn(async move {
            while let Some(msg) = ctrl_out_rx.recv().await {
                let Ok(wire) = encode_control_message_bytes(&msg) else {
                    break;
                };
                if bus_for_ctrl
                    .send_bytes(control_stream_id, wire, CONTROL_SEND_TIMEOUT)
                    .await
                    .is_err()
                {
                    break;
                }
                if matches!(
                    msg,
                    PluginControlMessage::SessionReady { .. }
                        | PluginControlMessage::DisplaysChanged { .. }
                ) {
                    display_tx.send_modify(|count| *count += 1);
                } else if matches!(
                    msg,
                    PluginControlMessage::CapturePaused { .. }
                        | PluginControlMessage::CaptureResumed { .. }
                ) {
                    capture_tx.send_replace(());
                }
            }
            // The video loop may still be waiting on its own credit.
            stop_input(&state_for_ctrl, &input_for_ctrl);
        });

        let cursors = CursorSender::new(ctrl_out_tx.clone(), start_params.cursor_images);
        self.start_input_thread(
            input_rx,
            &input_state,
            start_params.cursor_images,
            &cursors,
            &ctrl_out_tx,
        );

        let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCommand>(256);
        let (ack_tx, ack_rx) = mpsc::channel::<AckSample>(64);
        let backend = Arc::clone(&self.backend);
        let bus = self.bus.clone();
        let input_tx_for_loop = input_tx.clone();
        let input_state_for_loop = Arc::clone(&input_state);

        let key = viewer_key.to_owned();
        self.viewers.spawn(async move {
            run_viewer_loop(
                backend,
                bus,
                video_stream_id,
                displays,
                active_display_index,
                start_params,
                cmd_rx,
                ack_rx,
                display_rx,
                Some(capture_rx),
                ctrl_out_tx,
                cursors,
                input_tx_for_loop,
                input_state_for_loop,
            )
            .await;
            (key, control_stream_id, video_stream_id)
        });

        self.running.insert(
            viewer_key.to_string(),
            RunningViewer {
                cmd_tx,
                ack_tx,
                input_tx,
                input_state,
                control_stream_id,
                video_stream_id,
            },
        );
    }

    fn start_input_thread(
        &self,
        mut input_rx: mpsc::Receiver<InputTaskCommand>,
        input_state: &Arc<Mutex<InputRoutingState>>,
        cursor_images: bool,
        cursors: &CursorSender,
        ctrl_out_tx: &mpsc::Sender<PluginControlMessage>,
    ) {
        // Dedicated high-priority OS thread for input injection (decoupled from video & Tokio).
        let backend_for_input = Arc::clone(&self.backend);
        let state_for_input = Arc::clone(input_state);
        let input_owner = Arc::clone(&self.input_owner);
        let input_cursors = cursors.clone();
        let ctrl_for_input = ctrl_out_tx.clone();
        let _ = std::thread::Builder::new()
            .name("yuyu-rd-input".into())
            .spawn(move || {
                let mut uipi = UipiNoticeTracker::default();
                let mut last_perm_notice: Option<Instant> = None;
                let backend = backend_for_input.as_ref();
                while let Some(cmd) = input_rx.blocking_recv() {
                    #[cfg(test)]
                    if let InputTaskCommand::Barrier(entered, resume) = cmd {
                        let _ = entered.send(());
                        let _ = resume.recv();
                        continue;
                    }
                    let mut owner = input_owner.lock().unwrap_or_else(|e| e.into_inner());
                    let (stopped, generation) = {
                        let st = state_for_input.lock().unwrap_or_else(|e| e.into_inner());
                        (st.stopped, st.generation)
                    };
                    if stopped {
                        break;
                    }
                    if owner.owns(&state_for_input)
                        && (matches!(cmd, InputTaskCommand::ReleaseAll)
                            || owner
                                .current
                                .as_ref()
                                .is_some_and(|(_, previous)| *previous != generation))
                    {
                        owner.release(backend);
                    }
                    if let InputTaskCommand::Inject(route, event) = cmd {
                        let current = || {
                            state_for_input
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .route()
                        };
                        if current() != Some(route) {
                            continue;
                        }
                        if !owner.owns(&state_for_input) {
                            owner.release(backend);
                            // Recheck after a potentially slow platform release.
                            if current() != Some(route) {
                                continue;
                            }
                            owner.current = Some((state_for_input.clone(), route.generation));
                        }
                        let state = state_for_input.lock().unwrap_or_else(|e| e.into_inner());
                        if state.route() != Some(route)
                            || !state.capture_current(backend, route.display_id)
                        {
                            continue;
                        }
                        let result = backend.inject_input(
                            route.display_id,
                            &event,
                            route.map_primary_modifier,
                            cursor_images,
                        );
                        drop(state);
                        drop(owner);
                        match result {
                            InputResult::Ok(Some(cursor)) => input_cursors.send(cursor),
                            InputResult::Ok(None) => {}
                            InputResult::UipiBlocked(msg) => {
                                if uipi.on_blocked(Instant::now(), NOTICE_RATE_LIMIT) {
                                    let _ = ctrl_for_input.try_send(PluginControlMessage::Notice {
                                        code: NoticeCode::UipiBlocked,
                                        message: msg,
                                    });
                                }
                            }
                            InputResult::PermissionDenied(msg) => {
                                let now = Instant::now();
                                let should_send = last_perm_notice
                                    .map(|t| now.duration_since(t) >= NOTICE_RATE_LIMIT)
                                    .unwrap_or(true);
                                if should_send {
                                    last_perm_notice = Some(now);
                                    let _ = ctrl_for_input.try_send(PluginControlMessage::Notice {
                                        code: NoticeCode::PermissionLost,
                                        message: msg,
                                    });
                                }
                            }
                        }
                    } else {
                        drop(owner);
                        if matches!(cmd, InputTaskCommand::ReportCursor) {
                            let id = state_for_input
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .initial_cursor_target();
                            if let Some((x, y, visible, shape)) =
                                id.and_then(|id| backend.cursor_state(id))
                            {
                                input_cursors.send(crate::cursor::CursorState {
                                    x,
                                    y,
                                    visible,
                                    shape,
                                    image: None,
                                });
                            }
                        }
                    }
                    if uipi.is_blocked()
                        && uipi.ends_with(backend_for_input.foreground_access())
                        && ctrl_for_input
                            .try_send(PluginControlMessage::Notice {
                                code: NoticeCode::UipiCleared,
                                message: String::new(),
                            })
                            .is_ok()
                    {
                        uipi.on_cleared_sent();
                    }
                }
                let mut owner = input_owner.lock().unwrap_or_else(|e| e.into_inner());
                if owner.owns(&state_for_input) {
                    owner.release(backend);
                }
            });
    }

    async fn handle_stream_closed(&mut self, stream_id: u32) {
        self.bus.mark_closed(stream_id);
        if self.audio.as_ref().is_some_and(|audio| audio.id == stream_id) {
            self.audio = None;
            return;
        }
        let Some(role) = self.stream_roles.remove(&stream_id) else {
            return;
        };
        let viewer_key = match role {
            StreamRole::Control { viewer_key, .. } | StreamRole::Video { viewer_key } => viewer_key,
        };
        if let Some(running) = self.running.remove(&viewer_key) {
            running.stop();
            let other_sid = if running.control_stream_id == stream_id {
                running.video_stream_id
            } else {
                running.control_stream_id
            };
            self.stream_roles.remove(&other_sid);
            let _ = self.bus.end_stream(other_sid).await;
        }
        self.pending.remove(&viewer_key);
    }
}

/// Commands dispatched to the dedicated off-Tokio encoder OS thread.
enum EncoderWorkerCmd {
    Configure {
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        reply: Option<oneshot::Sender<(VideoCodec, bool)>>,
    },
    Encode {
        frame: Arc<CapturedFrame>,
        options: EncodeOptions,
        fps: Option<u32>,
        bitrate_bps: u32,
        jpeg_quality: u8,
        meta: FrameEncodeMeta,
    },
    Stop,
}

struct EncoderWorkerHandle {
    tx: mpsc::Sender<EncoderWorkerCmd>,
    in_flight: Arc<AtomicU32>,
}

impl EncoderWorkerHandle {
    fn spawn(
        backend: Arc<dyn PlatformBackend>,
        output_tx: mpsc::UnboundedSender<AsyncEncodedOutput>,
        ctrl_out_tx: mpsc::Sender<PluginControlMessage>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<EncoderWorkerCmd>(8);
        let in_flight = Arc::new(AtomicU32::new(0));

        let _ = std::thread::Builder::new()
            .name("yuyu-rd-encode".into())
            .spawn(move || {
                // Report skipped synchronous frames just like empty async
                // callbacks so the pipeline can retry a stationary picture.
                let skipped = |meta| {
                    let _ = output_tx.send(AsyncEncodedOutput {
                        frame: None,
                        meta,
                        encoded_at: Instant::now(),
                    });
                };
                let mut codec = VideoCodec::H264;
                let mut target_w: u32 = 1280;
                let mut target_h: u32 = 720;
                let mut target_fps: u32 = 30;
                let mut encoder: Option<Box<dyn VideoEncoder>> = None;

                let init_h264 = |backend: &Arc<dyn PlatformBackend>,
                                 output_tx: &mpsc::UnboundedSender<AsyncEncodedOutput>,
                                 ctrl_out_tx: &mpsc::Sender<PluginControlMessage>,
                                 w: u32,
                                 h: u32,
                                 fps: u32,
                                 bitrate: u32|
                 -> (VideoCodec, Option<Box<dyn VideoEncoder>>, bool) {
                    if let Some(hw) =
                        backend.create_h264_encoder(w, h, fps, bitrate, Some(output_tx.clone()))
                    {
                        let is_hw = hw.is_hardware();
                        return (VideoCodec::H264, Some(hw), is_hw);
                    }
                    if backend.hardware_encoder_available() {
                        let _ = ctrl_out_tx.try_send(PluginControlMessage::Notice {
                            code: NoticeCode::EncoderFallback,
                            message: "Hardware H.264 encoder unavailable for this resolution; switched to OpenH264 software encoding.".into(),
                        });
                    }
                    match OpenH264Encoder::new(w, h, fps, bitrate) {
                        Ok(sw) => (VideoCodec::H264, Some(Box::new(sw)), false),
                        Err(err) => {
                            eprintln!(
                                "[yuyu-remote-desktop] OpenH264 init error: {err}; falling back to JPEG"
                            );
                            let _ = ctrl_out_tx.try_send(PluginControlMessage::Notice {
                                code: NoticeCode::EncoderFallback,
                                message: format!("H.264 encoder failed ({err}); falling back to JPEG."),
                            });
                            (VideoCodec::Jpeg, None, false)
                        }
                    }
                };

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        EncoderWorkerCmd::Stop => break,
                        EncoderWorkerCmd::Configure {
                            codec: req_codec,
                            width,
                            height,
                            fps,
                            bitrate_bps,
                            reply,
                        } => {
                            target_w = width;
                            target_h = height;
                            target_fps = fps;
                            if req_codec == VideoCodec::Jpeg {
                                codec = VideoCodec::Jpeg;
                                encoder = None;
                                if let Some(r) = reply {
                                    let _ = r.send((VideoCodec::Jpeg, false));
                                }
                            } else {
                                // Drop old encoder before creating new one so HW sessions drain cleanly.
                                drop(encoder.take());
                                let (actual_codec, new_enc, is_hw) = init_h264(
                                    &backend,
                                    &output_tx,
                                    &ctrl_out_tx,
                                    width,
                                    height,
                                    fps,
                                    bitrate_bps,
                                );
                                codec = actual_codec;
                                encoder = new_enc;
                                if let Some(r) = reply {
                                    let _ = r.send((actual_codec, is_hw));
                                }
                            }
                        }
                        EncoderWorkerCmd::Encode {
                            frame,
                            options,
                            fps,
                            bitrate_bps,
                            jpeg_quality,
                            mut meta,
                        } => {
                            meta.encode_started_at = Instant::now();
                            match codec {
                                VideoCodec::H264 => {
                                    if encoder
                                        .as_ref()
                                        .map(|e| e.dimensions() != (target_w, target_h))
                                        .unwrap_or(true)
                                    {
                                        drop(encoder.take());
                                        let (actual_codec, new_enc, _) = init_h264(
                                            &backend,
                                            &output_tx,
                                            &ctrl_out_tx,
                                            target_w,
                                            target_h,
                                            target_fps,
                                            bitrate_bps,
                                        );
                                        codec = actual_codec;
                                        encoder = new_enc;
                                    }

                                    let Some(ref mut enc) = encoder else {
                                        skipped(meta);
                                        continue;
                                    };
                                    if let Some(fps) = fps {
                                        target_fps = fps;
                                        enc.update_fps(fps);
                                    }
                                    enc.update_bitrate(bitrate_bps);

                                    match enc.submit_captured(&frame, options, meta) {
                                        Ok(EncodeSubmitResult::SubmittedAsync) => {
                                            // Async hardware callback will deliver to `output_tx`;
                                            // `in_flight` will be decremented when receiver pops it.
                                        }
                                        Ok(EncodeSubmitResult::Immediate(Some(encoded))) => {
                                            let _ = output_tx.send(AsyncEncodedOutput {
                                                frame: Some(encoded),
                                                meta,
                                                encoded_at: Instant::now(),
                                            });
                                        }
                                        Ok(EncodeSubmitResult::Immediate(None)) => {
                                            skipped(meta);
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[yuyu-remote-desktop] H.264 encode error: {err}"
                                            );
                                            if enc.is_hardware() {
                                                drop(encoder.take());
                                                if let Ok(mut sw) = OpenH264Encoder::new(
                                                    target_w,
                                                    target_h,
                                                    target_fps,
                                                    bitrate_bps,
                                                ) {
                                                    let fb_opts = EncodeOptions {
                                                        force_keyframe: true,
                                                        quality_refine: false,
                                                    };
                                                    let fb_meta = FrameEncodeMeta {
                                                        emit_config: true,
                                                        ..meta
                                                    };
                                                    let res = sw
                                                        .submit_captured(&frame, fb_opts, fb_meta)
                                                        .ok();
                                                    encoder = Some(Box::new(sw));
                                                    let _ = ctrl_out_tx.try_send(
                                                        PluginControlMessage::Notice {
                                                            code: NoticeCode::EncoderFallback,
                                                            message: "Hardware H.264 encoder error; switched to software OpenH264.".into(),
                                                        },
                                                    );
                                                    if let Some(EncodeSubmitResult::Immediate(
                                                        Some(encoded),
                                                    )) = res
                                                    {
                                                        let _ = output_tx.send(AsyncEncodedOutput {
                                                            frame: Some(encoded),
                                                            meta: fb_meta,
                                                            encoded_at: Instant::now(),
                                                        });
                                                    } else {
                                                        skipped(meta);
                                                    }
                                                } else {
                                                    skipped(meta);
                                                }
                                            } else {
                                                skipped(meta);
                                            }
                                        }
                                    }
                                }
                                VideoCodec::Jpeg => {
                                    let encoded_jpeg = frame.with_bgra(|bgra, stride| {
                                        let owned_resized;
                                        let (pix, s) = if frame.width != target_w
                                            || frame.height != target_h
                                        {
                                            owned_resized = resize_bgra_if_needed(
                                                bgra,
                                                frame.width,
                                                frame.height,
                                                stride,
                                                target_w,
                                                target_h,
                                            );
                                            (owned_resized.0.as_slice(), owned_resized.1)
                                        } else {
                                            (bgra, stride)
                                        };
                                        backend
                                            .encode_jpeg_fast(
                                                pix,
                                                target_w,
                                                target_h,
                                                s,
                                                jpeg_quality,
                                            )
                                            .or_else(|| {
                                                encode_jpeg_software(
                                                    pix,
                                                    target_w,
                                                    target_h,
                                                    s,
                                                    jpeg_quality,
                                                )
                                                .ok()
                                            })
                                    });
                                    if let Some(Some(payload)) = encoded_jpeg {
                                        let _ = output_tx.send(AsyncEncodedOutput {
                                            frame: Some(EncodedFrame {
                                                avcc_config: None,
                                                payload,
                                                is_keyframe: true,
                                                hardware_encoded: false,
                                            }),
                                            meta,
                                            encoded_at: Instant::now(),
                                        });
                                    } else {
                                        skipped(meta);
                                    }
                                }
                            }
                        }
                    }
                }
                drop(encoder);
            });

        Self { tx, in_flight }
    }

    fn current_in_flight(&self) -> u32 {
        self.in_flight.load(Ordering::Acquire)
    }

    fn mark_output_received(&self) {
        dec_in_flight(&self.in_flight);
    }

    fn try_submit_encode(
        &self,
        frame: Arc<CapturedFrame>,
        options: EncodeOptions,
        fps: Option<u32>,
        bitrate_bps: u32,
        jpeg_quality: u8,
        meta: FrameEncodeMeta,
    ) -> bool {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        if self
            .tx
            .try_send(EncoderWorkerCmd::Encode {
                frame,
                options,
                fps,
                bitrate_bps,
                jpeg_quality,
                meta,
            })
            .is_err()
        {
            dec_in_flight(&self.in_flight);
            return false;
        }
        true
    }
}

fn dec_in_flight(counter: &AtomicU32) {
    let mut cur = counter.load(Ordering::Acquire);
    while cur > 0 {
        match counter.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

#[derive(Default)]
struct TelemetryTracker {
    sent_timestamps: VecDeque<Instant>,
    timing: FrameTimingMetrics,
    initialized: bool,
}

impl TelemetryTracker {
    fn record_sent(
        &mut self,
        now: Instant,
        capture_to_encode_ms: f64,
        encode_ms: f64,
        encode_to_send_ms: f64,
        send_ms: f64,
    ) {
        self.sent_timestamps.push_back(now);
        self.prune(now);
        if !self.initialized {
            self.timing = FrameTimingMetrics {
                capture_to_encode_ms,
                encode_ms,
                encode_to_send_ms,
                send_ms,
            };
            self.initialized = true;
        } else {
            self.timing.capture_to_encode_ms =
                0.8 * self.timing.capture_to_encode_ms + 0.2 * capture_to_encode_ms;
            self.timing.encode_ms = 0.8 * self.timing.encode_ms + 0.2 * encode_ms;
            self.timing.encode_to_send_ms =
                0.8 * self.timing.encode_to_send_ms + 0.2 * encode_to_send_ms;
            self.timing.send_ms = 0.8 * self.timing.send_ms + 0.2 * send_ms;
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&ts) = self.sent_timestamps.front() {
            if now.saturating_duration_since(ts) > Duration::from_secs(1) {
                self.sent_timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    fn current_fps(&mut self, now: Instant) -> f64 {
        self.prune(now);
        self.sent_timestamps.len() as f64
    }
}

#[derive(Clone, Copy)]
enum DisplayStage {
    AwaitingNotice { replay: bool },
    AwaitingPicture,
    Streaming,
}

struct ViewerPipeline {
    capture: capture::CaptureNotices,
    display_stage: DisplayStage,
    bus: StreamBusHandle,
    video_stream_id: u32,
    ctrl_out_tx: mpsc::Sender<PluginControlMessage>,
    codec: VideoCodec,
    hardware_used: bool,
    local_cursor: bool,
    cursor_images: bool,
    displays: Vec<DisplayInfo>,
    active_display_index: u8,
    target_w: u32,
    target_h: u32,
    abr: AbrController,
    dirty: FrameDirtyDetector,
    encoder_worker: EncoderWorkerHandle,
    /// Apply only the last FPS change when the next picture reaches the encoder.
    next_encoder_fps: Option<u32>,
    last_sent_avcc: Option<Vec<u8>>,
    /// Single-slot latest-frame cache for frames arriving before `next_due` or while encoder/ABR is busy.
    pending_frame: Option<Arc<CapturedFrame>>,
    /// Most recently captured/sent frame (zero-copy `Arc`) for unpause, keyframe replay, and static refine.
    last_frame: Option<Arc<CapturedFrame>>,
    feed: CaptureFeed,
    /// When the shown display was asked for. Pictures captured before that are of an earlier one.
    shown_since: Instant,
    last_submission: Option<Instant>,
    next_due: Instant,
    tail_timer_deadline: Option<Instant>,
    static_refine_deadline: Option<Instant>,
    refined_since_last_motion: bool,
    telemetry: TelemetryTracker,
}

impl ViewerPipeline {
    fn await_display_notice(&mut self, input: &Mutex<InputRoutingState>) {
        input.lock().unwrap_or_else(|e| e.into_inner()).applied();
        self.display_stage = DisplayStage::AwaitingNotice {
            replay: self.last_frame.is_some(),
        };
    }

    fn display_announced(&mut self) {
        let DisplayStage::AwaitingNotice { replay } = self.display_stage else {
            return;
        };
        self.display_stage = DisplayStage::AwaitingPicture;
        self.last_sent_avcc = None;
        // Video has its own credit and may have raced the notice. A viewer
        // can discard that picture and still ACK it, even on a static screen.
        if replay {
            self.request_keyframe();
        }
    }

    fn pause_encoding(&mut self) {
        // A stationary desktop may never produce another capture after resume.
        if let Some(latest) = self.pending_frame.take() {
            self.last_frame = Some(latest);
        }
        self.tail_timer_deadline = None;
        self.static_refine_deadline = None;
    }

    fn set_video_rate(&mut self, rate: Option<(u32, u32)>) {
        if rate.is_none() && !self.abr.app_controls_rate() {
            return;
        }
        let now = Instant::now();
        let previous_fps = self.abr.target_fps();
        let mode_changed = rate.is_some() != self.abr.app_controls_rate();
        self.abr.set_video_rate(rate, now);
        let taking_over = mode_changed && rate.is_some();
        if taking_over && self.feed.target().fps != self.abr.profile().target_fps {
            self.apply_capture_target(self.active_display().id);
        }
        let fps = self.abr.target_fps();
        if fps == 0 {
            self.pause_encoding();
            return;
        }
        if fps != previous_fps || mode_changed {
            self.sync_frame_rate();
        }
        if self.abr.is_paused() {
            return;
        }
        if previous_fps == 0 {
            self.replay_latest();
        } else if self.pending_frame.is_some() {
            self.flush_pending_frame_at(now);
        }
    }

    fn sync_frame_rate(&mut self) {
        self.next_encoder_fps = Some(self.abr.target_fps().max(1));
        if let Some(last) = self.last_submission {
            self.next_due = last + self.abr.frame_interval();
        }
    }

    fn request_keyframe(&mut self) {
        self.abr
            .request_keyframe_with_reason(true, IdrReason::ViewerRequest);
        self.replay_latest();
    }

    fn replay_latest(&mut self) {
        self.dirty.reset();
        self.next_due = Instant::now();
        let latest = self
            .pending_frame
            .take()
            .or_else(|| self.last_frame.clone());
        if let Some(cached) = latest {
            self.on_captured_frame(cached, true);
        }
    }

    fn active_display(&self) -> DisplayInfo {
        self.displays
            .iter()
            .find(|d| d.index == self.active_display_index)
            .or_else(|| self.displays.first())
            .cloned()
            .unwrap_or(DisplayInfo {
                id: 1,
                index: 0,
                name: "Primary Display".into(),
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                primary: true,
            })
    }

    fn is_frame_dirty(&mut self, frame: &CapturedFrame, force_dirty: bool) -> bool {
        if force_dirty {
            return true;
        }
        match frame.dirty_hint {
            Some(true) => true,
            Some(false) => false,
            None => frame
                .with_bgra(|bgra, stride| {
                    self.dirty
                        .observe_bgra(bgra, frame.width, frame.height, stride)
                        == FrameDelta::Changed
                })
                .unwrap_or(true),
        }
    }

    /// Attempts to submit `frame` to the off-thread encoder according to ABR budget.
    /// Returns `true` if submitted to the encoder; returns `false` if gated by ABR or encoder capacity.
    fn try_submit_to_encoder(
        &mut self,
        frame: Arc<CapturedFrame>,
        now: Instant,
        quality_refine: bool,
    ) -> bool {
        if self.abr.is_paused() || !self.feed.is_current() {
            return false;
        }
        // At app rates the next decision needs the actual size of this frame.
        let capacity = if self.abr.app_controls_rate() {
            1
        } else {
            MAX_ENCODER_IN_FLIGHT
        };
        let in_flight = self.encoder_worker.current_in_flight();
        if in_flight >= capacity {
            return false;
        }

        let decision = self.abr.on_dirty_frame(now);
        let FrameDecision::Encode {
            force_keyframe,
            emit_config,
            bitrate_bps,
            jpeg_quality,
            idr_reason,
        } = decision
        else {
            return false;
        };

        // The initial IDR request clears only when its packet is sent. Keep
        // the latest picture in the tail slot until that first encode returns.
        if self.codec == VideoCodec::H264 && idr_reason == Some(IdrReason::Initial) && in_flight > 0
        {
            return false;
        }

        let meta = FrameEncodeMeta {
            width: self.target_w,
            height: self.target_h,
            display_index: self.feed.picture_index(self.active_display_index),
            timestamp_us: frame.timestamp_us,
            cursor_included: frame.cursor_included,
            emit_config,
            is_refinement: quality_refine && !force_keyframe,
            captured_at: frame.captured_at,
            encode_started_at: now,
        };
        let options = EncodeOptions {
            force_keyframe,
            // Keep the final P-frame, but do not spend the next interaction's budget on it.
            quality_refine: meta.is_refinement && !self.abr.app_controls_rate(),
        };

        let submitted = self.encoder_worker.try_submit_encode(
            Arc::clone(&frame),
            options,
            self.next_encoder_fps,
            bitrate_bps,
            jpeg_quality,
            meta,
        );
        if submitted {
            self.next_encoder_fps = None;
            self.last_frame = Some(frame);
            if !quality_refine {
                self.last_submission = Some(now);
                // Keep small timer delays out of the next deadline. After an idle
                // interval, start a new cadence so two frames cannot run back to back.
                let interval = self.abr.frame_interval();
                let scheduled = self.next_due + interval;
                self.next_due = if self.abr.app_controls_rate() && scheduled <= now {
                    now + interval
                } else {
                    scheduled.max(now)
                };
            }
        }
        submitted
    }

    fn retry_deadline(&self, now: Instant) -> Instant {
        let due = self
            .abr
            .pacing_deadline()
            .unwrap_or(self.next_due)
            .max(self.next_due);
        if due > now {
            due
        } else {
            // A busy encoder normally wakes us on completion, but it may skip a frame.
            now + self.abr.frame_interval()
        }
    }

    /// Handles a newly captured frame using deadline scheduling + single-slot latest-frame overwrite.
    fn on_captured_frame(&mut self, frame: Arc<CapturedFrame>, force_dirty: bool) {
        if self.abr.is_paused() {
            self.last_frame = Some(frame);
            return;
        }

        // A clean first sample can be the only sample on a static desktop.
        let first = self.last_frame.is_none() && self.pending_frame.is_none();
        if !self.is_frame_dirty(&frame, force_dirty) && !first {
            return;
        }

        // Motion occurred: cancel any pending static quality refinement.
        self.refined_since_last_motion = false;
        self.static_refine_deadline = None;

        let now = Instant::now();
        if !force_dirty && now < self.next_due {
            // Arrived ahead of deadline: overwrite single-slot cache (never queued) and arm tail timer.
            self.pending_frame = Some(frame);
            self.tail_timer_deadline = Some(self.retry_deadline(now));
            return;
        }

        if self.try_submit_to_encoder(Arc::clone(&frame), now, false) {
            self.pending_frame = None;
            self.tail_timer_deadline = None;
        } else {
            // Gated by ABR budget or encoder busy: retain latest frame so tail/ACK immediately flushes it.
            self.pending_frame = Some(frame);
            self.tail_timer_deadline = Some(self.retry_deadline(now));
        }
    }

    /// Attempts to flush the single-slot cached latest frame (called on `tail_timer` or after `video.ack`).
    fn flush_pending_frame(&mut self) {
        self.flush_pending_frame_at(Instant::now());
    }

    fn flush_pending_frame_at(&mut self, now: Instant) {
        let Some(frame) = self.pending_frame.take() else {
            self.tail_timer_deadline = None;
            return;
        };
        if now < self.next_due {
            self.pending_frame = Some(frame);
            self.tail_timer_deadline = Some(self.retry_deadline(now));
            return;
        }
        if self.try_submit_to_encoder(Arc::clone(&frame), now, false) {
            self.tail_timer_deadline = None;
        } else {
            // Still paced by ABR or encoder busy — keep single-slot cache without forcing IDR.
            self.pending_frame = Some(frame);
            self.tail_timer_deadline = Some(self.retry_deadline(now));
        }
    }

    /// Submit one final P-frame after motion ceases.
    fn trigger_static_refinement(&mut self) {
        self.trigger_static_refinement_at(Instant::now());
    }

    fn trigger_static_refinement_at(&mut self, now: Instant) {
        self.static_refine_deadline = None;
        if self.refined_since_last_motion
            || self.codec != VideoCodec::H264
            || self.abr.is_paused()
            || self.pending_frame.is_some()
        {
            return;
        }
        let Some(frame) = self.last_frame.clone() else {
            return;
        };
        let paced = self.abr.app_controls_rate();
        if (!paced || now >= self.next_due) && self.try_submit_to_encoder(frame, now, true) {
            self.refined_since_last_motion = true;
        } else if paced {
            self.static_refine_deadline = Some(self.retry_deadline(now));
        }
    }

    // No newer capture may arrive. Retry only the latest submission, with
    // normal pacing, and never replace an even newer picture in the tail slot.
    fn retry_latest(&mut self, meta: FrameEncodeMeta) {
        if self.pending_frame.is_some() {
            self.flush_pending_frame();
        } else if !meta.is_refinement
            && self
                .last_frame
                .as_ref()
                .is_some_and(|frame| frame.captured_at == meta.captured_at)
        {
            self.pending_frame = self.last_frame.clone();
            self.tail_timer_deadline = Some(self.retry_deadline(Instant::now()));
        }
    }

    /// Sends a completed encoded video frame over the Stream Bus using zero-copy `Bytes`.
    /// Returns `false` ONLY on fatal stream/transport closure; on `CreditTimeout`, drops ONLY
    /// the current frame, triggers post-encode IDR recovery, and returns `true` to keep streaming!
    async fn handle_encoded_output(
        &mut self,
        out: AsyncEncodedOutput,
        input_state: &Mutex<InputRoutingState>,
    ) -> bool {
        self.encoder_worker.mark_output_received();
        if !self.feed.is_current() {
            return true;
        }

        if self.abr.is_paused() {
            if self.abr.target_fps() == 0 && out.frame.is_some() {
                self.abr
                    .request_keyframe_with_reason(true, IdrReason::Initial);
            }
            return true;
        }

        // The next frame is a keyframe after a switch, so leaving these out breaks no picture.
        let of_shown_display = out.meta.captured_at >= self.shown_since
            && out.meta.display_index == self.feed.picture_index(self.active_display_index);
        if !of_shown_display {
            if self.pending_frame.is_some() {
                self.flush_pending_frame();
            }
            return true;
        }
        let Some(encoded_frame) = out.frame else {
            self.retry_latest(out.meta);
            return true;
        };

        if (self.capture.resuming || matches!(self.display_stage, DisplayStage::AwaitingPicture))
            && self.codec == VideoCodec::H264
            && (!encoded_frame.is_keyframe || encoded_frame.avcc_config.is_none())
        {
            // A delta already being encoded when the notice went out may
            // depend on a discarded picture. Start a new decoding chain.
            self.abr
                .request_keyframe_with_reason(true, IdrReason::Reconfigure);
            self.retry_latest(out.meta);
            return true;
        }

        let send_start = Instant::now();
        let mut sent_config = false;

        if self.codec == VideoCodec::H264 {
            if let Some(ref avcc) = encoded_frame.avcc_config {
                let config_changed = self.last_sent_avcc.as_deref() != Some(avcc.as_slice());
                if out.meta.emit_config || config_changed || self.last_sent_avcc.is_none() {
                    let cfg_seq = self.abr.alloc_seq();
                    let hdr = VideoFrameHeader::new(
                        FrameKind::H264Config,
                        out.meta.display_index,
                        out.meta.cursor_included,
                        encoded_frame.hardware_encoded,
                        cfg_seq,
                        out.meta.timestamp_us,
                        out.meta.width as u16,
                        out.meta.height as u16,
                        avcc.len() as u32,
                    );
                    if let Ok(pkt_bytes) = encode_video_packet_bytes(&hdr, avcc) {
                        match self.send_picture(pkt_bytes).await {
                            Ok(()) => {
                                self.last_sent_avcc = Some(avcc.clone());
                                sent_config = true;
                            }
                            Err(StreamSendError::CreditTimeout) => {
                                // Drop ONLY this frame (0 bytes written); keep session alive and request IDR+config.
                                self.abr.on_post_encode_drop(Instant::now());
                                self.abr
                                    .request_keyframe_with_reason(true, IdrReason::PostEncodeDrop);
                                self.retry_latest(out.meta);
                                return true;
                            }
                            Err(_) => return false,
                        }
                    }
                }
            }
        }

        let frame_seq = self.abr.alloc_seq();
        let kind = match self.codec {
            VideoCodec::H264 => {
                if encoded_frame.is_keyframe {
                    FrameKind::H264Key
                } else {
                    FrameKind::H264Delta
                }
            }
            VideoCodec::Jpeg => FrameKind::JpegFrame,
        };
        let hdr = VideoFrameHeader::new(
            kind,
            out.meta.display_index,
            out.meta.cursor_included,
            encoded_frame.hardware_encoded,
            frame_seq,
            out.meta.timestamp_us,
            out.meta.width as u16,
            out.meta.height as u16,
            encoded_frame.payload.len() as u32,
        );
        let Ok(pkt_bytes) = encode_video_packet_bytes(&hdr, &encoded_frame.payload) else {
            return true;
        };
        let wire_bytes = pkt_bytes.len() as u32;

        match self.send_picture(pkt_bytes).await {
            Ok(()) => {
                let send_end = Instant::now();
                if !self.feed.is_current() {
                    return true;
                }
                if self.capture.resuming {
                    let locked = self.feed.state().is_some_and(|s| s as u8 == 1);
                    if !self
                        .capture_notice(PluginControlMessage::CaptureResumed {
                            seq: frame_seq,
                            locked,
                            display_id: Some(self.active_display().id),
                            display_index: Some(out.meta.display_index),
                        })
                        .await
                    {
                        return false;
                    }
                    if !self.feed.is_current() {
                        return true;
                    }
                    self.capture.resuming = false;
                }
                match &mut self.display_stage {
                    DisplayStage::AwaitingNotice { replay } => *replay = true,
                    DisplayStage::AwaitingPicture
                        if kind == FrameKind::JpegFrame || self.last_sent_avcc.is_some() =>
                    {
                        let shown = self
                            .displays
                            .iter()
                            .find(|d| d.index == self.active_display_index)
                            .map(|d| d.id);
                        let mut state = input_state.lock().unwrap_or_else(|e| e.into_inner());
                        state.capture = self.feed.state().map(|s| (s, self.feed.interrupted()));
                        state.shown_id = shown;
                        self.display_stage = DisplayStage::Streaming;
                    }
                    _ => {}
                }
                let capture_to_encode_ms = out
                    .meta
                    .encode_started_at
                    .saturating_duration_since(out.meta.captured_at)
                    .as_secs_f64()
                    * 1000.0;
                let encode_ms = out
                    .encoded_at
                    .saturating_duration_since(out.meta.encode_started_at)
                    .as_secs_f64()
                    * 1000.0;
                let encode_to_send_ms = send_start
                    .saturating_duration_since(out.encoded_at)
                    .as_secs_f64()
                    * 1000.0;
                let send_ms = send_end.saturating_duration_since(send_start).as_secs_f64() * 1000.0;
                self.telemetry.record_sent(
                    send_end,
                    capture_to_encode_ms,
                    encode_ms,
                    encode_to_send_ms,
                    send_ms,
                );

                let was_keyframe = matches!(kind, FrameKind::H264Key | FrameKind::JpegFrame);
                let emitted_cfg = sent_config || self.codec == VideoCodec::Jpeg;
                self.abr.on_media_frame_sent(
                    frame_seq,
                    wire_bytes,
                    was_keyframe,
                    emitted_cfg,
                    send_end,
                );

                // Arm 300ms static-frame refinement timer after motion frames (never re-arm after refinement itself).
                if !out.meta.is_refinement
                    && self.codec == VideoCodec::H264
                    && self.pending_frame.is_none()
                    && !self.refined_since_last_motion
                {
                    self.static_refine_deadline = Some(send_end + STATIC_REFINE_DELAY);
                }

                // If a frame was waiting while encoder was busy, try flushing now.
                if self.pending_frame.is_some() {
                    self.flush_pending_frame();
                }
                true
            }
            Err(StreamSendError::CreditTimeout) => {
                // Non-fatal backpressure timeout (0 bytes emitted): drop ONLY this frame,
                // schedule post-encode IDR recovery, and keep the viewer session alive!
                self.abr.on_post_encode_drop(Instant::now());
                self.retry_latest(out.meta);
                true
            }
            Err(_) => false,
        }
    }

    async fn set_quality(&mut self, quality: QualityPreset) {
        let previous = self.feed.target();
        let asked_at = Instant::now();
        self.abr.set_preset(quality);
        self.reconfigure_target(IdrReason::Reconfigure).await;

        // Checked capture only asks the OS for a new sample when the target changes.
        if self.feed.state().is_none() {
            return;
        }
        if previous == self.feed.target() {
            self.replay_latest();
        } else if (previous.width, previous.height) != (self.target_w, self.target_h) {
            self.discard_pictures_before(asked_at);
        }
    }

    async fn reconfigure_target(&mut self, reason: IdrReason) {
        let disp = self.active_display();
        let (new_w, new_h) = compute_target_dimensions_for_profile(
            disp.width,
            disp.height,
            self.abr.profile(),
            self.abr.recommended_max_height(),
        );
        let dims_changed = new_w != self.target_w || new_h != self.target_h;
        self.target_w = new_w;
        self.target_h = new_h;
        self.dirty.reset();
        self.last_sent_avcc = None;
        self.abr.request_keyframe_with_reason(true, reason);

        if self.abr.app_controls_rate() {
            self.sync_frame_rate();
            if self.pending_frame.is_some() {
                self.tail_timer_deadline = Some(Instant::now());
            }
        }
        self.apply_capture_target(disp.id);
        if dims_changed && self.codec == VideoCodec::H264 {
            let (reply_tx, reply_rx) = oneshot::channel();
            let _ = self
                .encoder_worker
                .tx
                .send(EncoderWorkerCmd::Configure {
                    codec: self.codec,
                    width: self.target_w,
                    height: self.target_h,
                    fps: self.abr.target_fps().max(1),
                    bitrate_bps: self.abr.target_bitrate_bps(),
                    reply: Some(reply_tx),
                })
                .await;
            if let Ok((actual_codec, is_hw)) = reply_rx.await {
                self.codec = actual_codec;
                self.hardware_used = is_hw;
            }
        }
    }

    /// Has the feed capture `display_id` as this viewer is to see it now, and lets go of every
    /// picture of the display shown before.
    fn apply_capture_target(&mut self, display_id: u32) {
        let asked_at = Instant::now();
        let switched = self.feed.set_target(CaptureTarget {
            display_id,
            width: self.target_w,
            height: self.target_h,
            // App rates pace the encoder. Capture stays at the preset's frame rate.
            fps: if self.abr.app_controls_rate() {
                self.abr.profile().target_fps
            } else {
                self.abr.target_fps().max(1)
            },
            local_cursor: self.local_cursor,
            cursor_images: self.cursor_images,
        });
        if switched {
            self.discard_pictures_before(asked_at);
        }
    }

    fn discard_pictures_before(&mut self, asked_at: Instant) {
        self.shown_since = asked_at;
        self.pending_frame = None;
        self.last_frame = None;
        self.tail_timer_deadline = None;
        self.static_refine_deadline = None;
        self.refined_since_last_motion = false;
    }

    fn emit_stats(&mut self) {
        let now = Instant::now();
        let abr_stats = self.abr.stats_at(now);
        let fps = self.telemetry.current_fps(now);
        let _ = self
            .ctrl_out_tx
            .try_send(PluginControlMessage::SessionStats {
                fps,
                bitrate_bps: abr_stats.target_bitrate_bps,
                estimated_bandwidth_bps: abr_stats.estimated_bandwidth_bps,
                width: self.target_w,
                height: self.target_h,
                rtt_ms: abr_stats.ewma_rtt_ms,
                min_rtt_ms: abr_stats.min_rtt_ms,
                queue_delay_ms: abr_stats.queue_delay_ms,
                decode_ms: abr_stats.ewma_decode_ms,
                in_flight_frames: abr_stats.in_flight as u32,
                in_flight_bytes: abr_stats.in_flight_bytes,
                dropped_frames: abr_stats.dropped_frames,
                keyframes_last_minute: abr_stats.keyframes_last_minute,
                idr_reasons: abr_stats.idr_reasons,
                timing: self.telemetry.timing,
                hardware: self.hardware_used,
                local_cursor: self.local_cursor,
            });
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_viewer_loop(
    backend: Arc<dyn PlatformBackend>,
    bus: StreamBusHandle,
    video_stream_id: u32,
    displays: Vec<DisplayInfo>,
    active_display_index: u8,
    start: StartParams,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    mut ack_rx: mpsc::Receiver<AckSample>,
    mut display_rx: tokio::sync::watch::Receiver<u64>,
    capture_rx: Option<tokio::sync::watch::Receiver<()>>,
    ctrl_out_tx: mpsc::Sender<PluginControlMessage>,
    cursors: CursorSender,
    input_tx: mpsc::Sender<InputTaskCommand>,
    input_state: Arc<Mutex<InputRoutingState>>,
) {
    let abr = AbrController::new_with_transport(start.quality, start.transport_hint);
    let initial_display = displays
        .iter()
        .find(|d| d.index == active_display_index)
        .or_else(|| displays.first());
    let (src_w, src_h, disp_id) = initial_display
        .map(|d| (d.width, d.height, d.id))
        .unwrap_or((1280, 720, 1));
    let (target_w, target_h) =
        compute_target_dimensions_for_profile(src_w, src_h, abr.profile(), None);

    let (encoded_tx, mut encoded_rx) = mpsc::unbounded_channel::<AsyncEncodedOutput>();
    let encoder_worker =
        EncoderWorkerHandle::spawn(Arc::clone(&backend), encoded_tx, ctrl_out_tx.clone());

    let (init_reply_tx, init_reply_rx) = oneshot::channel();
    let _ = encoder_worker
        .tx
        .send(EncoderWorkerCmd::Configure {
            codec: start.codec,
            width: target_w,
            height: target_h,
            fps: abr.target_fps(),
            bitrate_bps: abr.target_bitrate_bps(),
            reply: Some(init_reply_tx),
        })
        .await;
    let (actual_codec, hardware_used) = init_reply_rx.await.unwrap_or((start.codec, false));

    let ready_msg = PluginControlMessage::SessionReady {
        viewer_id: start.viewer_id.clone(),
        displays: displays.clone(),
        active_display_index,
        codec: actual_codec,
        hardware: hardware_used,
        width: target_w,
        height: target_h,
    };
    if ctrl_out_tx.send(ready_msg).await.is_err() {
        let _ = encoder_worker.tx.try_send(EncoderWorkerCmd::Stop);
        stop_input(&input_state, &input_tx);
        return;
    }

    let shown_since = Instant::now();
    let feed = CaptureFeed::new(
        Arc::clone(&backend),
        CaptureTarget {
            display_id: disp_id,
            width: target_w,
            height: target_h,
            fps: abr.target_fps(),
            local_cursor: start.local_cursor,
            cursor_images: start.cursor_images,
        },
    );

    let mut pipeline = ViewerPipeline {
        capture: capture::CaptureNotices {
            written: capture_rx,
            resuming: false,
        },
        display_stage: DisplayStage::AwaitingNotice { replay: false },
        bus,
        video_stream_id,
        ctrl_out_tx: ctrl_out_tx.clone(),
        codec: actual_codec,
        hardware_used,
        local_cursor: start.local_cursor,
        cursor_images: start.cursor_images,
        displays,
        active_display_index,
        target_w,
        target_h,
        abr,
        dirty: FrameDirtyDetector::new(),
        encoder_worker,
        next_encoder_fps: None,
        last_sent_avcc: None,
        pending_frame: None,
        last_frame: None,
        feed,
        shown_since,
        last_submission: None,
        next_due: Instant::now(),
        tail_timer_deadline: None,
        static_refine_deadline: None,
        refined_since_last_motion: false,
        telemetry: TelemetryTracker::default(),
    };

    let mut stats_interval = tokio::time::interval(STATS_REPORT_INTERVAL);
    stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_cursor_key = None;
    let mut paused = false;
    let mut screen_saver = ScreenSaverGuard::default();
    let mut updates = DisplayUpdates::default();

    loop {
        // Waiting wakes the loop only once. Recheck the current target after a
        // screen saver clears or playback resumes, before taking another event.
        updates
            .check_wait(pipeline.feed.first_frame_overdue() && !paused && !screen_saver.is_told());
        let tail_deadline = pipeline.tail_timer_deadline;
        let refine_deadline = pipeline.static_refine_deadline;

        tokio::select! {
            biased;

            // A failed writer cannot recover, even with more commands queued.
            _ = ctrl_out_tx.closed() => break,

            // Priority 1: Control commands (Stop, pause, keyframe, quality, display switch).
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                if cmd_rx.is_closed() { break; }
                match cmd {
                    SessionCommand::Stop => break,
                    SessionCommand::DisplaysChanged(new_displays) => {
                        let prev = pipeline.displays.iter().find(|d| d.index == pipeline.active_display_index);
                        let index = index_after_poll(&new_displays, prev.map(|d| d.id));
                        let next = new_displays.iter().find(|d| d.index == index);
                        let target = next.map(|d| d.id);
                        let switched = prev.map(|d| d.id) != target;
                        let reconfigure = prev != next;
                        if !switched && target.is_some() && index != pipeline.active_display_index {
                            pipeline.feed.renumber(index);
                        }
                        pipeline.displays = new_displays;
                        pipeline.active_display_index = index;
                        if reconfigure {
                            pipeline.reconfigure_target(IdrReason::Reconfigure).await;
                        }
                        pipeline.await_display_notice(&input_state);
                        updates.changed(&pipeline, switched);
                    }
                    SessionCommand::Control(ctrl) => match ctrl {
                        HostControlMessage::SessionSetQuality { quality } => {
                            pipeline.set_quality(quality).await;
                        }
                        HostControlMessage::SessionSelectDisplay { display_index } => {
                            if pipeline.displays.iter().any(|d| d.index == display_index) {
                                let switched = pipeline.active_display_index != display_index;
                                if !switched {
                                    pipeline.feed.retry();
                                }
                                pipeline.active_display_index = display_index;
                                pipeline.reconfigure_target(IdrReason::Reconfigure).await;
                                pipeline.await_display_notice(&input_state);
                                updates.changed(&pipeline, switched);
                            }
                        }
                        HostControlMessage::SessionSetLocalCursor { local_cursor } => {
                            if pipeline.local_cursor != local_cursor {
                                pipeline.local_cursor = local_cursor;
                                let disp = pipeline.active_display();
                                pipeline.apply_capture_target(disp.id);
                            }
                        }
                        HostControlMessage::VideoPause { paused: next } => {
                            paused = next;
                            pipeline.abr.set_paused(paused);
                            if paused {
                                pipeline.pause_encoding();
                            } else {
                                pipeline.replay_latest();
                            }
                        }
                        HostControlMessage::VideoRate(rate) => {
                            pipeline.set_video_rate(match rate {
                                VideoRate::App { bitrate_bps, fps } => Some((bitrate_bps, fps)),
                                VideoRate::Automatic {} => None,
                            });
                        }
                        HostControlMessage::VideoRequestKeyframe => pipeline.request_keyframe(),
                        HostControlMessage::SessionSetMode { .. }
                        | HostControlMessage::SessionSetModifierMap { .. }
                        | HostControlMessage::VideoAck { .. }
                        | HostControlMessage::Input { .. }
                        | HostControlMessage::InputReleaseAll
                        | HostControlMessage::SessionStart { .. } => {}
                    }
                }
            }

            // Wait for capacity alongside commands and capture, even if the
            // desktop is static. Closed outputs cannot recover.
            written = display_rx.changed() => {
                if written.is_err() { break; }
                if updates.announced(*display_rx.borrow_and_update()) {
                    pipeline.display_announced();
                }
            }
            slot = ctrl_out_tx.reserve(), if updates.pending() => {
                let Ok(slot) = slot else { break };
                updates.send(slot);
            }

            // Priority 2: Viewer video ACKs (bounded non-blocking intake, drains batch to latest).
            ack = ack_rx.recv() => {
                let Some(first_ack) = ack else { break };
                let now = Instant::now();
                let mut res_changed = pipeline.abr.on_ack_sample(first_ack, now);
                while let Ok(more_ack) = ack_rx.try_recv() {
                    if pipeline.abr.on_ack_sample(more_ack, Instant::now()) {
                        res_changed = true;
                    }
                }
                if res_changed {
                    pipeline.reconfigure_target(IdrReason::Reconfigure).await;
                }
                if !pipeline.abr.app_controls_rate() && pipeline.pending_frame.is_some() {
                    pipeline.flush_pending_frame();
                }
            }

            // Priority 3: Encoded frames ready from the dedicated encoder thread or async VideoToolbox callback.
            encoded = encoded_rx.recv() => {
                let Some(out) = encoded else { break };
                if !pipeline.handle_encoded_output(out, &input_state).await {
                    break;
                }
            }

            // Priority 4: Tail-frame flush timer (ensures final UI change renders within 1 frame interval).
            _ = async {
                match tail_deadline {
                    Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                pipeline.flush_pending_frame();
            }

            // Priority 5: Static-frame quality refinement (~300 ms after motion stops).
            _ = async {
                match refine_deadline {
                    Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                pipeline.trigger_static_refinement();
            }

            // Priority 6: Inbound capture frames & cursor state updates from OS backend.
            ev = pipeline.feed.next() => {
                match ev {
                    FeedEvent::Paused(reason) => {
                        {
                            let mut state = input_state.lock().unwrap_or_else(|e| e.into_inner());
                            state.shown_id = None;
                            state.invalidate(&input_tx);
                        }
                        pipeline.invalidate_picture();
                        if !pipeline.capture_notice(PluginControlMessage::CapturePaused { reason: reason.into() }).await {
                            break;
                        }
                    }
                    FeedEvent::Frame(frame) => {
                        updates.captured();
                        if let ScreenSaverAction::Notify(code) = screen_saver.on_captured() {
                            updates.saver(code);
                        }
                        pipeline.on_captured_frame(frame, false);
                    }
                    // Nobody watches a paused viewer, so its screen saver is left alone.
                    FeedEvent::Blocked if paused => {}
                    FeedEvent::Blocked => {
                        let probe = Arc::clone(&backend);
                        let state = tokio::task::spawn_blocking(move || probe.screen_saver_state())
                            .await
                            .unwrap_or(ScreenSaverState::Unknown);
                        let controls = input_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .mode
                            == SessionMode::Control;
                        match screen_saver.on_capture_blocked(state, controls, Instant::now()) {
                            ScreenSaverAction::None => {}
                            ScreenSaverAction::Notify(code) => updates.saver(code),
                            ScreenSaverAction::Close => {
                                let closer = Arc::clone(&backend);
                                let _ = tokio::task::spawn_blocking(move || {
                                    closer.close_screen_saver()
                                })
                                .await;
                            }
                        }
                    }
                    FeedEvent::CursorState(cursor) => {
                        let key = cursor.key();
                        if last_cursor_key != Some(key) {
                            last_cursor_key = Some(key);
                            cursors.send(cursor);
                        }
                    }
                    FeedEvent::Lost(msg) => {
                        updates.lost(msg);
                    }
                    FeedEvent::Waiting => continue,
                }
            }

            // Priority 7: Periodic diagnostics HUD telemetry.
            _ = stats_interval.tick() => {
                pipeline.emit_stats();
                let _ = input_tx.try_send(InputTaskCommand::CheckState);
            }
        }
    }

    // Release OS capture, encoder, and input resources cleanly on viewer exit.
    stop_input(&input_state, &input_tx);
    let _ = pipeline.encoder_worker.tx.try_send(EncoderWorkerCmd::Stop);
}

#[cfg(test)]
mod display_tests;
#[cfg(test)]
mod rate_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{CaptureEvent, CaptureStream};
    use bytes::Bytes;
    use rd_ipc::{
        encode_bus_frame, encode_credit_payload, encode_open_payload, BusFrame, BusFrameDecoder,
        BusFrameType, StreamBusClient,
    };
    use rd_protocol::{
        encode_control_message, ControlMessageDecoder, CursorShape, VideoPacketDecoder,
    };
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn decoupled_input_executes_without_waiting_on_video_credit_and_credit_timeout_keeps_session_alive(
    ) {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);
        let backend = crate::platform::create_backend(true);
        let mut mgr = SessionManager::new(backend, client.handle.clone());

        let mgr_task = tokio::spawn(async move {
            while let Some(ev) = client.events.recv().await {
                let done = matches!(ev, BusEvent::Disconnected { .. });
                mgr.handle_bus_event(ev).await;
                if done {
                    break;
                }
            }
        });

        // Open rd/control (stream 2) and rd/video (stream 4) with a TINY video credit window (1 byte!)
        // so video frame sends will hit CreditTimeout immediately while input MUST still succeed fast!
        let open_ctrl = BusFrame {
            frame_type: BusFrameType::Open,
            stream_id: 2,
            payload: Bytes::from(
                encode_open_payload(&OpenPayload {
                    host_id: None,
                    plugin_id: None,
                    channel: "rd/control".into(),
                    init_window: Some(262_144),
                    meta: Some(BTreeMap::from([(
                        "viewerId".into(),
                        serde_json::Value::String("v-test".into()),
                    )])),
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                })
                .unwrap(),
            ),
        };
        let open_vid = BusFrame {
            frame_type: BusFrameType::Open,
            stream_id: 4,
            payload: Bytes::from(
                encode_open_payload(&OpenPayload {
                    host_id: None,
                    plugin_id: None,
                    channel: "rd/video".into(),
                    init_window: Some(0), // deliberately 0 to force CreditTimeout on video!
                    meta: Some(BTreeMap::from([(
                        "viewerId".into(),
                        serde_json::Value::String("v-test".into()),
                    )])),
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                })
                .unwrap(),
            ),
        };
        server_io
            .write_all(&encode_bus_frame(&open_ctrl).unwrap())
            .await
            .unwrap();
        server_io
            .write_all(&encode_bus_frame(&open_vid).unwrap())
            .await
            .unwrap();

        // Start session in control mode.
        let start_ctrl = encode_control_message(&HostControlMessage::SessionStart {
            viewer_id: "v-test".into(),
            mode: SessionMode::Control,
            quality: QualityPreset::Smooth,
            codec: VideoCodec::H264,
            display_index: 0,
            map_primary_modifier: true,
            local_cursor: true,
            cursor_images: false,
            transport_hint: None,
        })
        .unwrap();
        server_io
            .write_all(
                &encode_bus_frame(&BusFrame {
                    frame_type: BusFrameType::Data,
                    stream_id: 2,
                    payload: Bytes::from(start_ctrl),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        // Send a relative mouse input immediately — MUST produce `cursor.state` quickly even
        // while `rd/video` has 4 bytes credit and is hitting CreditTimeout!
        let input_wire = encode_control_message(&HostControlMessage::Input {
            event: RemoteDesktopInputEvent::MouseMoveRel {
                dx: 24.0,
                dy: -12.0,
            },
        })
        .unwrap();
        server_io
            .write_all(
                &encode_bus_frame(&BusFrame {
                    frame_type: BusFrameType::Data,
                    stream_id: 2,
                    payload: Bytes::from(input_wire),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let mut bus_dec = BusFrameDecoder::new();
        let mut ctrl_dec = ControlMessageDecoder::new();
        let mut vid_dec = VideoPacketDecoder::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut saw_ready = false;
        let mut saw_cursor = false;
        let mut saw_video_after_credit = false;
        let mut granted_video_credit = false;

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && !(saw_ready && saw_cursor && saw_video_after_credit) {
            let read_res =
                tokio::time::timeout(Duration::from_millis(100), server_io.read(&mut buf)).await;
            if let Ok(Ok(n)) = read_res {
                assert!(n > 0);
                for frame in bus_dec.push(&buf[..n]).unwrap() {
                    if frame.frame_type == BusFrameType::Data && frame.stream_id == 2 {
                        for msg in ctrl_dec
                            .push::<PluginControlMessage>(&frame.payload)
                            .unwrap()
                        {
                            match msg {
                                PluginControlMessage::SessionReady { .. } => saw_ready = true,
                                PluginControlMessage::CursorState { .. } => saw_cursor = true,
                                _ => {}
                            }
                        }
                    } else if frame.frame_type == BusFrameType::Data && frame.stream_id == 4 {
                        for pkt in vid_dec.push(&frame.payload).unwrap() {
                            if pkt.header.frame_kind == FrameKind::H264Key {
                                saw_video_after_credit = true;
                            }
                        }
                    } else if frame.frame_type == BusFrameType::End && frame.stream_id == 4 {
                        panic!("video stream MUST NOT terminate on CreditTimeout!");
                    }
                }
            }

            // Once cursor arrived (proving decoupled input worked while video was stalled!),
            // wait past VIDEO_CREDIT_TIMEOUT (700ms) and THEN grant 1 MiB credit so the session
            // proves it stayed alive across CreditTimeout and resumed streaming an IDR!
            if saw_ready && saw_cursor && !granted_video_credit {
                tokio::time::sleep(Duration::from_millis(750)).await;
                granted_video_credit = true;
                let credit = BusFrame {
                    frame_type: BusFrameType::Credit,
                    stream_id: 4,
                    payload: Bytes::copy_from_slice(&encode_credit_payload(1_048_576)),
                };
                server_io
                    .write_all(&encode_bus_frame(&credit).unwrap())
                    .await
                    .unwrap();
            }
        }

        assert!(saw_ready, "expected session.ready");
        assert!(
            saw_cursor,
            "expected decoupled cursor.state while video credit was starved"
        );
        assert!(
            saw_video_after_credit,
            "expected H264_KEY after video credit resumed following CreditTimeout"
        );

        drop(server_io);
        let _ = tokio::time::timeout(Duration::from_secs(2), mgr_task).await;
    }

    /// Capture starts beside the session, so it can come a moment after `session.ready`.
    async fn wait_for_capture(started: &Mutex<Option<mpsc::Sender<CaptureEvent>>>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "capture never started");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// A Windows-like host with an elevated window or an unprotected screen saver.
    #[derive(Default)]
    struct RestrictedBackend {
        elevated: std::sync::atomic::AtomicBool,
        saver: std::sync::atomic::AtomicBool,
        closed: AtomicU32,
        capture: Mutex<Option<mpsc::Sender<CaptureEvent>>>,
    }

    impl RestrictedBackend {
        fn capture(&self, event: CaptureEvent) {
            let capture = self.capture.lock().unwrap();
            capture.as_ref().unwrap().try_send(event).unwrap();
        }
    }

    impl PlatformBackend for RestrictedBackend {
        fn platform_name(&self) -> &'static str {
            "test"
        }
        fn hardware_encoder_available(&self) -> bool {
            false
        }
        fn probe_permissions(&self) -> rd_protocol::PermissionsState {
            rd_protocol::PermissionsState {
                screen_recording: true,
                accessibility: true,
            }
        }
        fn request_permission(
            &self,
            _permission: rd_protocol::PermissionKind,
        ) -> (bool, rd_protocol::PermissionsState) {
            (true, self.probe_permissions())
        }
        fn list_displays(&self) -> Vec<DisplayInfo> {
            // This backend captures and receives input on display 1.
            vec![DisplayInfo {
                id: 1,
                index: 0,
                name: "Test Display".into(),
                width: 64,
                height: 64,
                scale_factor: 1.0,
                primary: true,
            }]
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
            let (tx, rx) = mpsc::channel(4);
            *self.capture.lock().unwrap() = Some(tx);
            Ok((Box::new(ControlledCaptureStream), rx))
        }
        fn cursor_state(&self, _display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
            None
        }
        fn inject_input(
            &self,
            _display_id: u32,
            event: &RemoteDesktopInputEvent,
            _map_primary_modifier: bool,
            _cursor_images: bool,
        ) -> InputResult {
            let release = matches!(
                event,
                RemoteDesktopInputEvent::Key {
                    action: rd_protocol::KeyAction::Up,
                    ..
                }
            );
            if self.elevated.load(Ordering::SeqCst) && !release {
                return InputResult::UipiBlocked("blocked".into());
            }
            InputResult::Ok(None)
        }
        fn foreground_access(&self) -> crate::uipi::ForegroundAccess {
            crate::uipi::classify_foreground(
                false,
                false,
                Some(self.elevated.load(Ordering::SeqCst)),
            )
        }
        fn screen_saver_state(&self) -> ScreenSaverState {
            if self.saver.load(Ordering::SeqCst) {
                ScreenSaverState::Unprotected
            } else {
                ScreenSaverState::NotRunning
            }
        }
        fn close_screen_saver(&self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
            self.saver.store(false, Ordering::SeqCst);
        }
        fn release_all_inputs(&self) {}
    }

    #[tokio::test]
    async fn restriction_notices_end_on_the_same_connection() {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);
        let backend = Arc::new(RestrictedBackend::default());
        let mut mgr = SessionManager::new(backend.clone(), client.handle.clone());
        let mgr_task = tokio::spawn(async move {
            while let Some(ev) = client.events.recv().await {
                let done = matches!(ev, BusEvent::Disconnected { .. });
                mgr.handle_bus_event(ev).await;
                if done {
                    break;
                }
            }
        });

        for (stream_id, channel) in [(2, "rd/control"), (4, "rd/video")] {
            let payload = encode_open_payload(&OpenPayload {
                host_id: None,
                plugin_id: None,
                channel: channel.into(),
                init_window: Some(1_048_576),
                meta: Some(BTreeMap::from([(
                    "viewerId".into(),
                    serde_json::Value::String("v-test".into()),
                )])),
                peer_device_id: None,
                peer_device_name: None,
                via: None,
            })
            .unwrap();
            let open = BusFrame {
                frame_type: BusFrameType::Open,
                stream_id,
                payload: Bytes::from(payload),
            };
            server_io
                .write_all(&encode_bus_frame(&open).unwrap())
                .await
                .unwrap();
        }

        async fn send(io: &mut tokio::io::DuplexStream, msg: HostControlMessage) {
            let data = BusFrame {
                frame_type: BusFrameType::Data,
                stream_id: 2,
                payload: Bytes::from(encode_control_message(&msg).unwrap()),
            };
            io.write_all(&encode_bus_frame(&data).unwrap())
                .await
                .unwrap();
        }
        fn key(action: rd_protocol::KeyAction) -> HostControlMessage {
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "KeyA".into(),
                    action,
                    modifiers: Vec::new(),
                },
            }
        }

        struct Notices {
            bus: BusFrameDecoder,
            control: ControlMessageDecoder,
            picture: bool,
        }
        impl Notices {
            /// Reads for `ms`, or until a notice came when `first` is set.
            async fn read(
                &mut self,
                io: &mut tokio::io::DuplexStream,
                ms: u64,
                first: bool,
            ) -> Vec<NoticeCode> {
                let mut codes = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let end = tokio::time::Instant::now() + Duration::from_millis(ms);
                while let Ok(read) = tokio::time::timeout_at(end, io.read(&mut buf)).await {
                    for frame in self.bus.push(&buf[..read.unwrap()]).unwrap() {
                        assert_ne!(frame.frame_type, BusFrameType::End);
                        if frame.frame_type == BusFrameType::Data && frame.stream_id == 4 {
                            self.picture = true;
                        }
                        if frame.frame_type != BusFrameType::Data || frame.stream_id != 2 {
                            continue;
                        }
                        let messages = self
                            .control
                            .push::<PluginControlMessage>(&frame.payload)
                            .unwrap();
                        codes.extend(messages.into_iter().filter_map(|m| match m {
                            PluginControlMessage::Notice { code, .. } => Some(code),
                            _ => None,
                        }));
                    }
                    if first
                        && !codes.is_empty()
                        && (codes != [NoticeCode::ScreenSaverCleared] || self.picture)
                    {
                        break;
                    }
                }
                codes
            }
        }
        let mut notices = Notices {
            picture: false,
            bus: BusFrameDecoder::new(),
            control: ControlMessageDecoder::new(),
        };

        send(
            &mut server_io,
            HostControlMessage::SessionStart {
                viewer_id: "v-test".into(),
                mode: SessionMode::View,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::Jpeg,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
            },
        )
        .await;
        while backend.capture.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // A view-only viewer is told about the saver, and taking control closes it.
        backend.saver.store(true, Ordering::SeqCst);
        backend.capture(CaptureEvent::Blocked);
        assert_eq!(
            notices.read(&mut server_io, 5_000, true).await,
            [NoticeCode::ScreenSaverViewOnly]
        );
        assert_eq!(backend.closed.load(Ordering::SeqCst), 0);
        send(
            &mut server_io,
            HostControlMessage::SessionSetMode {
                mode: SessionMode::Control,
            },
        )
        .await;
        assert_eq!(notices.read(&mut server_io, 200, false).await, []);
        backend.capture(CaptureEvent::Blocked);
        backend.capture(CaptureEvent::Frame(CapturedFrame::from_bgra(
            1,
            vec![0x40; 64 * 64 * 4],
            64,
            64,
            64 * 4,
            1,
            false,
            Some(true),
        )));
        assert_eq!(
            notices.read(&mut server_io, 5_000, true).await,
            [NoticeCode::ScreenSaverCleared]
        );
        assert_eq!(backend.closed.load(Ordering::SeqCst), 1);
        assert!(notices.picture);

        // A key release still goes through to an elevated window and proves nothing.
        backend.elevated.store(true, Ordering::SeqCst);
        send(&mut server_io, key(rd_protocol::KeyAction::Down)).await;
        send(&mut server_io, key(rd_protocol::KeyAction::Up)).await;
        assert_eq!(
            notices.read(&mut server_io, 1_500, false).await,
            [NoticeCode::UipiBlocked]
        );
        // It ends without new input, once, and is reported again at once when it is back.
        backend.elevated.store(false, Ordering::SeqCst);
        assert_eq!(
            notices.read(&mut server_io, 2_500, false).await,
            [NoticeCode::UipiCleared]
        );
        backend.elevated.store(true, Ordering::SeqCst);
        send(&mut server_io, key(rd_protocol::KeyAction::Down)).await;
        assert_eq!(
            notices.read(&mut server_io, 5_000, true).await,
            [NoticeCode::UipiBlocked]
        );

        drop(server_io);
        let _ = tokio::time::timeout(Duration::from_secs(2), mgr_task).await;
    }

    struct ControlledCaptureStream;
    impl CaptureStream for ControlledCaptureStream {
        fn reconfigure(
            &mut self,
            _width: u32,
            _height: u32,
            _fps: u32,
            _local_cursor: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct ControlledBackend {
        frame_tx: Mutex<Option<mpsc::Sender<CaptureEvent>>>,
    }

    impl ControlledBackend {
        fn new() -> (Arc<Self>, Arc<Mutex<Option<mpsc::Sender<CaptureEvent>>>>) {
            let holder = Arc::new(Mutex::new(None));
            let backend = Arc::new(Self {
                frame_tx: Mutex::new(None),
            });
            (backend, holder)
        }

        fn push_frame(&self, tick: u32, ts_us: u64) {
            let w = 320u32;
            let h = 180u32;
            let stride = (w as usize) * 4;
            let mut data = vec![0x20u8; stride * (h as usize)];
            // Distinct moving marker so every tick is visually different.
            let bx = ((tick as usize) * 20) % ((w as usize) - 32);
            for y in 20..52 {
                for x in bx..(bx + 32) {
                    let off = y * stride + x * 4;
                    data[off] = 0x1B;
                    data[off + 1] = 0x58;
                    data[off + 2] = 0xF2;
                    data[off + 3] = 255;
                }
            }
            if let Some(ref tx) = *self.frame_tx.lock().unwrap() {
                let _ = tx.try_send(CaptureEvent::Frame(CapturedFrame::from_bgra(
                    1,
                    data,
                    w,
                    h,
                    stride,
                    ts_us,
                    false,
                    Some(true),
                )));
            }
        }
    }

    impl PlatformBackend for ControlledBackend {
        fn platform_name(&self) -> &'static str {
            "test"
        }
        fn hardware_encoder_available(&self) -> bool {
            false
        }
        fn probe_permissions(&self) -> rd_protocol::PermissionsState {
            rd_protocol::PermissionsState {
                screen_recording: true,
                accessibility: true,
            }
        }
        fn request_permission(
            &self,
            _p: rd_protocol::PermissionKind,
        ) -> (bool, rd_protocol::PermissionsState) {
            (true, self.probe_permissions())
        }
        fn list_displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                id: 1,
                index: 0,
                name: "Controlled Display".into(),
                width: 320,
                height: 180,
                scale_factor: 1.0,
                primary: true,
            }]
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
            let (tx, rx) = mpsc::channel(8);
            *self.frame_tx.lock().unwrap() = Some(tx);
            Ok((Box::new(ControlledCaptureStream), rx))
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
            InputResult::Ok(None)
        }
    }

    #[tokio::test]
    async fn deadline_tail_flush_static_refinement_and_telemetry_work_end_to_end() {
        let (client_io, mut server_io) = tokio::io::duplex(512 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);
        let (backend, _unused) = ControlledBackend::new();
        let mut mgr = SessionManager::new(backend.clone(), client.handle.clone());

        let mgr_task = tokio::spawn(async move {
            while let Some(ev) = client.events.recv().await {
                let done = matches!(ev, BusEvent::Disconnected { .. });
                mgr.handle_bus_event(ev).await;
                if done {
                    break;
                }
            }
        });

        for (sid, chan) in [(2u32, "rd/control"), (4u32, "rd/video")] {
            let open = BusFrame {
                frame_type: BusFrameType::Open,
                stream_id: sid,
                payload: Bytes::from(
                    encode_open_payload(&OpenPayload {
                        host_id: None,
                        plugin_id: None,
                        channel: chan.into(),
                        init_window: Some(1_048_576),
                        meta: Some(BTreeMap::from([(
                            "viewerId".into(),
                            serde_json::Value::String("v-tail".into()),
                        )])),
                        peer_device_id: None,
                        peer_device_name: None,
                        via: None,
                    })
                    .unwrap(),
                ),
            };
            server_io
                .write_all(&encode_bus_frame(&open).unwrap())
                .await
                .unwrap();
        }

        let start_ctrl = encode_control_message(&HostControlMessage::SessionStart {
            viewer_id: "v-tail".into(),
            mode: SessionMode::View,
            quality: QualityPreset::Smooth, // 30 fps -> ~33 ms frame interval
            codec: VideoCodec::H264,
            display_index: 0,
            map_primary_modifier: true,
            local_cursor: true,
            cursor_images: false,
            transport_hint: None,
        })
        .unwrap();
        server_io
            .write_all(
                &encode_bus_frame(&BusFrame {
                    frame_type: BusFrameType::Data,
                    stream_id: 2,
                    payload: Bytes::from(start_ctrl),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let mut bus_dec = BusFrameDecoder::new();
        let mut ctrl_dec = ControlMessageDecoder::new();
        let mut vid_dec = VideoPacketDecoder::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut saw_ready = false;
        let mut media_frames: Vec<(FrameKind, u32, u64, Instant)> = Vec::new();
        let mut saw_stats = false;

        // Wait for session.ready so capture channel is bound.
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !saw_ready && Instant::now() < ready_deadline {
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(50), server_io.read(&mut buf)).await
            {
                for frame in bus_dec.push(&buf[..n]).unwrap() {
                    if frame.frame_type == BusFrameType::Data && frame.stream_id == 2 {
                        for msg in ctrl_dec
                            .push::<PluginControlMessage>(&frame.payload)
                            .unwrap()
                        {
                            if matches!(msg, PluginControlMessage::SessionReady { .. }) {
                                saw_ready = true;
                            }
                        }
                    }
                }
            }
        }
        assert!(saw_ready, "expected session.ready");
        wait_for_capture(&backend.frame_tx).await;

        // 1. Push frame 1 (immediate IDR) + frames 2 & 3 rapidly (within 4ms -> coalesced in single-slot cache).
        backend.push_frame(1, 10_000);
        tokio::time::sleep(Duration::from_millis(3)).await;
        backend.push_frame(2, 13_000);
        tokio::time::sleep(Duration::from_millis(2)).await;
        backend.push_frame(3, 15_000);

        // Drain incoming video & control packets for ~1.15s:
        // Expect:
        // - Frame 1 (H264Key, ts=10_000)
        // - Frame 3 via tail-frame flush at ~33ms (H264Delta, ts=15_000; frame 2 overwritten!)
        // - Static quality refinement P-frame at ~333ms (H264Delta, ts=15_000)
        // - Then 0 fps / 0 bytes idle for the remaining ~800ms!
        // - Plus at least 1 `session.stats` control message!
        let collect_until = Instant::now() + Duration::from_millis(1_150);
        while Instant::now() < collect_until {
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(40), server_io.read(&mut buf)).await
            {
                if n == 0 {
                    break;
                }
                for frame in bus_dec.push(&buf[..n]).unwrap() {
                    if frame.frame_type == BusFrameType::Data && frame.stream_id == 2 {
                        for msg in ctrl_dec
                            .push::<PluginControlMessage>(&frame.payload)
                            .unwrap()
                        {
                            if let PluginControlMessage::SessionStats {
                                idr_reasons,
                                keyframes_last_minute,
                                width,
                                height,
                                ..
                            } = msg
                            {
                                if idr_reasons.initial >= 1 {
                                    assert_eq!(idr_reasons.initial, 1);
                                    assert_eq!(keyframes_last_minute, 1);
                                    assert_eq!(width, 320);
                                    assert_eq!(height, 180);
                                    saw_stats = true;
                                }
                            }
                        }
                    } else if frame.frame_type == BusFrameType::Data && frame.stream_id == 4 {
                        for pkt in vid_dec.push(&frame.payload).unwrap() {
                            if matches!(
                                pkt.header.frame_kind,
                                FrameKind::H264Key | FrameKind::H264Delta
                            ) {
                                let seq = pkt.header.seq;
                                let wire_bytes =
                                    (rd_protocol::VIDEO_HEADER_BYTES + pkt.payload.len()) as u32;
                                media_frames.push((
                                    pkt.header.frame_kind,
                                    seq,
                                    pkt.header.timestamp_us,
                                    Instant::now(),
                                ));
                                // Send extended video.ack with recvAtUs & bytes!
                                let ack = encode_control_message(&HostControlMessage::VideoAck {
                                    seq,
                                    decode_ms: Some(2.5),
                                    recv_at_us: Some(pkt.header.timestamp_us + 5_000),
                                    bytes: Some(wire_bytes),
                                })
                                .unwrap();
                                server_io
                                    .write_all(
                                        &encode_bus_frame(&BusFrame {
                                            frame_type: BusFrameType::Data,
                                            stream_id: 2,
                                            payload: Bytes::from(ack),
                                        })
                                        .unwrap(),
                                    )
                                    .await
                                    .unwrap();
                            }
                        }
                    }
                }
            }
        }

        // Expect exactly 3 media frames total:
        // [0] initial IDR (ts=10_000)
        // [1] tail-flushed latest frame (ts=15_000, frame 2 dropped/overwritten)
        // [2] 300ms static-frame quality refinement P-frame (ts=15_000), then 0 fps idle!
        assert_eq!(
            media_frames.len(),
            3,
            "expected initial IDR + tail-flushed P + single 300ms static-refinement P then idle, got {media_frames:?}"
        );
        assert_eq!(media_frames[0].0, FrameKind::H264Key);
        assert_eq!(media_frames[0].2, 10_000);
        assert_eq!(media_frames[1].0, FrameKind::H264Delta);
        assert_eq!(media_frames[1].2, 15_000);
        assert_eq!(media_frames[2].0, FrameKind::H264Delta);
        assert_eq!(media_frames[2].2, 15_000);
        let refine_gap = media_frames[2]
            .3
            .saturating_duration_since(media_frames[1].3);
        assert!(
            refine_gap >= Duration::from_millis(240),
            "static refinement should fire ~300ms after motion stops, got {refine_gap:?}"
        );
        assert!(saw_stats, "expected session.stats telemetry message");

        drop(server_io);
        let _ = tokio::time::timeout(Duration::from_secs(2), mgr_task).await;
    }

    struct StubRecordingEncoder {
        width: u32,
        height: u32,
    }

    impl VideoEncoder for StubRecordingEncoder {
        fn is_hardware(&self) -> bool {
            true
        }
        fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }
        fn update_bitrate(&mut self, _bitrate_bps: u32) {}
        fn encode_bgra_with_options(
            &mut self,
            _bgra: &[u8],
            _width: u32,
            _height: u32,
            _stride: usize,
            _timestamp_us: u64,
            options: EncodeOptions,
        ) -> Result<Option<EncodedFrame>, String> {
            Ok(Some(EncodedFrame {
                avcc_config: None,
                payload: vec![0, 0, 0, 2, 0x65, 0x88],
                is_keyframe: options.force_keyframe,
                hardware_encoded: true,
            }))
        }
    }

    struct RecordingCaptureStream {
        configs: Arc<Mutex<Vec<(u32, u32, u32)>>>,
    }

    impl CaptureStream for RecordingCaptureStream {
        fn reconfigure(
            &mut self,
            width: u32,
            height: u32,
            fps: u32,
            _local_cursor: bool,
        ) -> Result<(), String> {
            self.configs.lock().unwrap().push((width, height, fps));
            Ok(())
        }
    }

    type RecordedEncoderConfigs = Arc<Mutex<Vec<(u32, u32, u32, u32)>>>;
    type RecordedCaptureConfigs = Arc<Mutex<Vec<(u32, u32, u32)>>>;

    struct FourKRecordingBackend {
        encoder_configs: RecordedEncoderConfigs,
        capture_configs: RecordedCaptureConfigs,
    }

    impl FourKRecordingBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                encoder_configs: Arc::new(Mutex::new(Vec::new())),
                capture_configs: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    impl PlatformBackend for FourKRecordingBackend {
        fn platform_name(&self) -> &'static str {
            "test-4k"
        }
        fn hardware_encoder_available(&self) -> bool {
            true
        }
        fn probe_permissions(&self) -> rd_protocol::PermissionsState {
            rd_protocol::PermissionsState {
                screen_recording: true,
                accessibility: true,
            }
        }
        fn request_permission(
            &self,
            _p: rd_protocol::PermissionKind,
        ) -> (bool, rd_protocol::PermissionsState) {
            (true, self.probe_permissions())
        }
        fn list_displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                id: 1,
                index: 0,
                name: "4K Retina Display".into(),
                width: 3840,
                height: 2160,
                scale_factor: 2.0,
                primary: true,
            }]
        }
        fn start_capture(
            &self,
            _display_id: u32,
            width: u32,
            height: u32,
            fps: u32,
            _local_cursor: bool,
            _cursor_images: bool,
        ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
            self.capture_configs
                .lock()
                .unwrap()
                .push((width, height, fps));
            let (_tx, rx) = mpsc::channel(4);
            Ok((
                Box::new(RecordingCaptureStream {
                    configs: Arc::clone(&self.capture_configs),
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
            _async_output_tx: Option<mpsc::UnboundedSender<AsyncEncodedOutput>>,
        ) -> Option<Box<dyn VideoEncoder>> {
            self.encoder_configs
                .lock()
                .unwrap()
                .push((width, height, fps, bitrate_bps));
            Some(Box::new(StubRecordingEncoder { width, height }))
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
            InputResult::Ok(None)
        }
    }

    #[tokio::test]
    async fn transport_hint_controls_auto_dimensions_and_persists_across_quality_toggles() {
        async fn run_case(
            transport_hint: Option<TransportHint>,
            toggle_smooth_and_back: bool,
        ) -> ((u32, u32), Vec<(u32, u32, u32, u32)>, Vec<(u32, u32, u32)>) {
            let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
            let mut client = StreamBusClient::from_async_stream(client_io);
            let backend = FourKRecordingBackend::new();
            let mut mgr = SessionManager::new(backend.clone(), client.handle.clone());

            let mgr_task = tokio::spawn(async move {
                while let Some(ev) = client.events.recv().await {
                    let done = matches!(ev, BusEvent::Disconnected { .. });
                    mgr.handle_bus_event(ev).await;
                    if done {
                        break;
                    }
                }
            });

            for (sid, chan) in [(2u32, "rd/control"), (4u32, "rd/video")] {
                let open = BusFrame {
                    frame_type: BusFrameType::Open,
                    stream_id: sid,
                    payload: Bytes::from(
                        encode_open_payload(&OpenPayload {
                            host_id: None,
                            plugin_id: None,
                            channel: chan.into(),
                            init_window: Some(1_048_576),
                            meta: Some(BTreeMap::from([(
                                "viewerId".into(),
                                serde_json::Value::String("v-4k".into()),
                            )])),
                            peer_device_id: None,
                            peer_device_name: None,
                            via: None,
                        })
                        .unwrap(),
                    ),
                };
                server_io
                    .write_all(&encode_bus_frame(&open).unwrap())
                    .await
                    .unwrap();
            }

            let start_ctrl = encode_control_message(&HostControlMessage::SessionStart {
                viewer_id: "v-4k".into(),
                mode: SessionMode::View,
                quality: QualityPreset::Auto,
                codec: VideoCodec::H264,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint,
            })
            .unwrap();
            server_io
                .write_all(
                    &encode_bus_frame(&BusFrame {
                        frame_type: BusFrameType::Data,
                        stream_id: 2,
                        payload: Bytes::from(start_ctrl),
                    })
                    .unwrap(),
                )
                .await
                .unwrap();

            let mut bus_dec = BusFrameDecoder::new();
            let mut ctrl_dec = ControlMessageDecoder::new();
            let mut buf = vec![0u8; 32 * 1024];
            let mut ready_dims: Option<(u32, u32)> = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while ready_dims.is_none() && Instant::now() < deadline {
                if let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_millis(50), server_io.read(&mut buf)).await
                {
                    for frame in bus_dec.push(&buf[..n]).unwrap() {
                        if frame.frame_type == BusFrameType::Data && frame.stream_id == 2 {
                            for msg in ctrl_dec
                                .push::<PluginControlMessage>(&frame.payload)
                                .unwrap()
                            {
                                if let PluginControlMessage::SessionReady {
                                    width, height, ..
                                } = msg
                                {
                                    ready_dims = Some((width, height));
                                }
                            }
                        }
                    }
                }
            }
            let ready_dims = ready_dims.expect("expected session.ready");

            if toggle_smooth_and_back {
                for quality in [QualityPreset::Smooth, QualityPreset::Auto] {
                    let wire =
                        encode_control_message(&HostControlMessage::SessionSetQuality { quality })
                            .unwrap();
                    server_io
                        .write_all(
                            &encode_bus_frame(&BusFrame {
                                frame_type: BusFrameType::Data,
                                stream_id: 2,
                                payload: Bytes::from(wire),
                            })
                            .unwrap(),
                        )
                        .await
                        .unwrap();
                }

                let wait_until = Instant::now() + Duration::from_secs(3);
                while backend.encoder_configs.lock().unwrap().len() < 3
                    && Instant::now() < wait_until
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }

            let wait_until = Instant::now() + Duration::from_secs(3);
            while backend
                .capture_configs
                .lock()
                .unwrap()
                .last()
                .map(|c| (c.0, c.1))
                != Some(ready_dims)
                && Instant::now() < wait_until
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let enc_cfgs = backend.encoder_configs.lock().unwrap().clone();
            let cap_cfgs = backend.capture_configs.lock().unwrap().clone();
            drop(server_io);
            let _ = tokio::time::timeout(Duration::from_secs(2), mgr_task).await;
            (ready_dims, enc_cfgs, cap_cfgs)
        }

        // 1. Direct (LAN) Auto starts at native 3840x2160 @ 60 fps, 10 Mbps, and restores it after Smooth -> Auto.
        let (lan_dims, lan_enc, lan_cap) = run_case(Some(TransportHint::Direct), true).await;
        assert_eq!(lan_dims, (3840, 2160));
        assert_eq!(
            lan_enc,
            vec![
                (3840, 2160, 60, 10_000_000),
                (1280, 720, 30, 1_500_000),
                (3840, 2160, 60, 10_000_000),
            ]
        );
        // The capture starts beside the session, so it may see only where the quality ended up.
        assert_eq!(lan_cap.first(), Some(&(3840, 2160, 60)));
        assert_eq!(lan_cap.last(), Some(&(3840, 2160, 60)));

        // 2. P2P / Relay / omitted Auto cap at 2560x1440 @ 60 fps, 5 Mbps.
        for hint in [Some(TransportHint::P2p), Some(TransportHint::Relay), None] {
            let (wan_dims, wan_enc, wan_cap) = run_case(hint, false).await;
            assert_eq!(wan_dims, (2560, 1440));
            assert_eq!(wan_enc, vec![(2560, 1440, 60, 5_000_000)]);
            assert_eq!(wan_cap, vec![(2560, 1440, 60)]);
        }
    }

    struct TrackingInputBackend {
        tracker: Mutex<crate::input_tracker::WindowsInputTracker>,
        release_calls: AtomicU32,
        injected_key_events: Mutex<Vec<crate::input_tracker::WinKeyEvent>>,
    }

    impl TrackingInputBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                tracker: Mutex::new(crate::input_tracker::WindowsInputTracker::new()),
                release_calls: AtomicU32::new(0),
                injected_key_events: Mutex::new(Vec::new()),
            })
        }

        fn has_held(&self) -> bool {
            self.tracker.lock().unwrap().has_held_inputs()
        }

        fn release_count(&self) -> u32 {
            self.release_calls.load(Ordering::Acquire)
        }
    }

    impl PlatformBackend for TrackingInputBackend {
        fn platform_name(&self) -> &'static str {
            "test-win-input"
        }
        fn hardware_encoder_available(&self) -> bool {
            false
        }
        fn probe_permissions(&self) -> rd_protocol::PermissionsState {
            rd_protocol::PermissionsState {
                screen_recording: true,
                accessibility: true,
            }
        }
        fn request_permission(
            &self,
            _p: rd_protocol::PermissionKind,
        ) -> (bool, rd_protocol::PermissionsState) {
            (true, self.probe_permissions())
        }
        fn list_displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                id: 1,
                index: 0,
                name: "Test Display".into(),
                width: 320,
                height: 180,
                scale_factor: 1.0,
                primary: true,
            }]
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
            let (tx, rx) = mpsc::channel(4);
            tx.try_send(crate::display_switch_tests::picture(1, 1))
                .unwrap();
            Ok((Box::new(ControlledCaptureStream), rx))
        }
        fn cursor_state(&self, _display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
            None
        }
        fn inject_input(
            &self,
            _display_id: u32,
            event: &RemoteDesktopInputEvent,
            map_primary_modifier: bool,
            _cursor_images: bool,
        ) -> InputResult {
            if let RemoteDesktopInputEvent::Key {
                code,
                action,
                modifiers,
            } = event
            {
                let ops = self.tracker.lock().unwrap().plan_key(
                    code,
                    *action,
                    modifiers,
                    map_primary_modifier,
                );
                self.injected_key_events.lock().unwrap().extend(ops);
            }
            InputResult::Ok(None)
        }
        fn release_all_inputs(&self) {
            self.release_calls.fetch_add(1, Ordering::AcqRel);
            let plan = self.tracker.lock().unwrap().release_all();
            self.injected_key_events
                .lock()
                .unwrap()
                .extend(plan.key_ups);
        }
    }

    #[tokio::test]
    async fn session_releases_held_modifiers_on_release_all_view_mode_pause_modmap_and_disconnect()
    {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);
        let backend = TrackingInputBackend::new();
        let mut mgr = SessionManager::new(backend.clone(), client.handle.clone());

        let mgr_task = tokio::spawn(async move {
            while let Some(ev) = client.events.recv().await {
                let done = matches!(ev, BusEvent::Disconnected { .. });
                mgr.handle_bus_event(ev).await;
                if done {
                    break;
                }
            }
        });

        for (sid, chan) in [(2u32, "rd/control"), (4u32, "rd/video")] {
            let open = BusFrame {
                frame_type: BusFrameType::Open,
                stream_id: sid,
                payload: Bytes::from(
                    encode_open_payload(&OpenPayload {
                        host_id: None,
                        plugin_id: None,
                        channel: chan.into(),
                        init_window: Some(1_048_576),
                        meta: Some(BTreeMap::from([(
                            "viewerId".into(),
                            serde_json::Value::String("v-keys".into()),
                        )])),
                        peer_device_id: None,
                        peer_device_name: None,
                        via: None,
                    })
                    .unwrap(),
                ),
            };
            server_io
                .write_all(&encode_bus_frame(&open).unwrap())
                .await
                .unwrap();
        }

        let send_ctrl = |msg: &HostControlMessage| {
            let wire = encode_control_message(msg).unwrap();
            encode_bus_frame(&BusFrame {
                frame_type: BusFrameType::Data,
                stream_id: 2,
                payload: Bytes::from(wire),
            })
            .unwrap()
        };

        server_io
            .write_all(&send_ctrl(&HostControlMessage::SessionStart {
                viewer_id: "v-keys".into(),
                mode: SessionMode::Control,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::Jpeg,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
            }))
            .await
            .unwrap();

        async fn wait_cond(cond: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cond() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(cond(), "timed out waiting for expected input tracker state");
        }

        // Wait for the first media packet before sending input.
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut bus = BusFrameDecoder::new();
            let mut buf = [0; 8192];
            loop {
                let n = server_io.read(&mut buf).await.unwrap();
                assert_ne!(n, 0);
                if bus
                    .push(&buf[..n])
                    .unwrap()
                    .iter()
                    .any(|f| f.frame_type == BusFrameType::Data && f.stream_id == 4)
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "MetaLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![rd_protocol::ModifierKey::Meta],
                },
            }))
            .await
            .unwrap();
        wait_cond(|| backend.has_held()).await;

        // A message from a newer host must not end the stream that the rest of this test uses.
        server_io
            .write_all(
                &encode_bus_frame(&BusFrame {
                    frame_type: BusFrameType::Data,
                    stream_id: 2,
                    payload: Bytes::from(
                        encode_control_message(&serde_json::json!({"type": "clipboard.offer"}))
                            .unwrap(),
                    ),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        // 1. Explicit `input.releaseAll` (blur / capture-off) clears held modifiers.
        server_io
            .write_all(&send_ctrl(&HostControlMessage::InputReleaseAll))
            .await
            .unwrap();
        wait_cond(|| !backend.has_held() && backend.release_count() >= 1).await;

        // 2. Switching `SessionSetMode` from Control -> View releases held modifiers.
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "ControlLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![rd_protocol::ModifierKey::Ctrl],
                },
            }))
            .await
            .unwrap();
        wait_cond(|| backend.has_held()).await;
        let prev_releases = backend.release_count();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::SessionSetMode {
                mode: SessionMode::View,
            }))
            .await
            .unwrap();
        wait_cond(|| !backend.has_held() && backend.release_count() > prev_releases).await;

        // 3. Re-enter Control, press AltLeft, then `VideoPause { paused: true }` releases it.
        server_io
            .write_all(&send_ctrl(&HostControlMessage::SessionSetMode {
                mode: SessionMode::Control,
            }))
            .await
            .unwrap();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "AltLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![rd_protocol::ModifierKey::Alt],
                },
            }))
            .await
            .unwrap();
        wait_cond(|| backend.has_held()).await;
        let prev_releases = backend.release_count();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::VideoPause { paused: true }))
            .await
            .unwrap();
        wait_cond(|| !backend.has_held() && backend.release_count() > prev_releases).await;

        // 4. Changing `map_primary_modifier` releases held modifiers before flipping mapping.
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "MetaLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![rd_protocol::ModifierKey::Meta],
                },
            }))
            .await
            .unwrap();
        wait_cond(|| backend.has_held()).await;
        let prev_releases = backend.release_count();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::SessionSetModifierMap {
                map_primary_modifier: false,
            }))
            .await
            .unwrap();
        wait_cond(|| !backend.has_held() && backend.release_count() > prev_releases).await;

        // 5. Hold ControlLeft + MetaLeft (now VK_LWIN) and drop connection -> both released!
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "ControlLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![rd_protocol::ModifierKey::Ctrl],
                },
            }))
            .await
            .unwrap();
        server_io
            .write_all(&send_ctrl(&HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "MetaLeft".into(),
                    action: rd_protocol::KeyAction::Down,
                    modifiers: vec![
                        rd_protocol::ModifierKey::Ctrl,
                        rd_protocol::ModifierKey::Meta,
                    ],
                },
            }))
            .await
            .unwrap();
        wait_cond(|| backend.tracker.lock().unwrap().held_keys().len() == 2).await;

        drop(server_io);
        let _ = tokio::time::timeout(Duration::from_secs(2), mgr_task).await;
        wait_cond(|| !backend.has_held()).await;

        // Verify every injected key down had a matching key up with identical (vk, extended).
        let events = backend.injected_key_events.lock().unwrap();
        let mut balance: HashMap<crate::keymap::WindowsKeySpec, i32> = HashMap::new();
        for ev in events.iter() {
            *balance.entry(ev.spec).or_insert(0) += if ev.is_up { -1 } else { 1 };
        }
        for (spec, count) in balance {
            assert_eq!(count, 0, "unbalanced key state for {spec:?}");
        }
    }
}
