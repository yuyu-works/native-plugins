//! Switching displays with a made-up computer: two displays, whose captures do what a test says.
//! A picture's timestamp tells which display, and which capture of it, the picture came from.

use crate::encoder::{AsyncEncodedOutput, EncodeOptions, EncodedFrame, VideoEncoder};
use crate::platform::{CaptureEvent, CaptureStream, CapturedFrame, InputResult, PlatformBackend};
use crate::screen_saver::ScreenSaverState;
use crate::session::SessionManager;
use bytes::Bytes;
use rd_ipc::{
    encode_bus_frame, encode_open_payload, BusEvent, BusFrame, BusFrameDecoder, BusFrameType,
    OpenPayload, StreamBusClient,
};
use rd_protocol::{
    encode_control_message, ControlMessageDecoder, CursorShape, DisplayInfo, FrameKind,
    HostControlMessage, NoticeCode, PermissionKind, PermissionsState, PluginControlMessage,
    QualityPreset, RemoteDesktopInputEvent, SessionMode, VideoCodec, VideoPacketDecoder,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

const FIRST: u32 = 11;
const SECOND: u32 = 22;
const CONTROL: u32 = 2;
const VIDEO: u32 = 4;

/// What the next capture of a display does. Without a plan it gives a picture at once.
#[derive(Clone, Copy)]
enum Plan {
    Silent,
    Blocked,
    BlockedThenPicture,
    Fails,
    /// The OS hands over another display's pictures.
    ShowsInstead(u32),
    Slow(Duration),
}

struct Capture {
    display_id: u32,
    tx: mpsc::Sender<CaptureEvent>,
}

pub(crate) struct Desk {
    plans: Mutex<HashMap<u32, VecDeque<Plan>>>,
    saver_probes: Mutex<VecDeque<ScreenSaverState>>,
    saver_closed: AtomicBool,
    pub(crate) inputs: Mutex<Vec<(u32, RemoteDesktopInputEvent)>>,
    pub(crate) releases: AtomicUsize,
    pub(crate) shift_held: AtomicBool,
    captures: Mutex<Vec<Capture>>,
    capture_started: tokio::sync::Notify,
    running: Arc<AtomicUsize>,
    pub(crate) capture_updates: Arc<Mutex<Vec<u32>>>,
    pub(crate) capture_status: std::sync::atomic::AtomicU64,
    permitted: AtomicBool,
    displays_on: AtomicBool,
    layout: Mutex<Option<Vec<DisplayInfo>>>,
    encode_time: Duration,
}

struct DeskStream {
    running: Arc<AtomicUsize>,
    capture_updates: Arc<Mutex<Vec<u32>>>,
}

impl CaptureStream for DeskStream {
    fn reconfigure(&mut self, _w: u32, _h: u32, fps: u32, _cursor: bool) -> Result<(), String> {
        self.capture_updates.lock().unwrap().push(fps);
        Ok(())
    }
}

impl Drop for DeskStream {
    fn drop(&mut self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn picture(display_id: u32, timestamp_us: u64) -> CaptureEvent {
    let (w, h) = (64u32, 36u32);
    CaptureEvent::Frame(CapturedFrame::from_bgra(
        display_id,
        vec![display_id as u8; (w * h * 4) as usize],
        w,
        h,
        (w * 4) as usize,
        timestamp_us,
        false,
        Some(true),
    ))
}

/// The timestamp of picture `n` of the `capture`th capture, counted over both displays.
fn stamp(display_id: u32, capture: usize, n: u64) -> u64 {
    display_id as u64 * 1_000_000 + capture as u64 * 1_000 + n
}

fn display_of(timestamp_us: u64) -> u32 {
    (timestamp_us / 1_000_000) as u32
}

impl Desk {
    pub(crate) fn new(encode_time: Duration) -> Arc<Self> {
        Arc::new(Self {
            plans: Mutex::default(),
            saver_probes: Mutex::default(),
            saver_closed: AtomicBool::new(false),
            inputs: Mutex::default(),
            releases: AtomicUsize::new(0),
            shift_held: AtomicBool::new(false),
            captures: Mutex::default(),
            capture_started: tokio::sync::Notify::new(),
            running: Arc::default(),
            capture_updates: Arc::default(),
            capture_status: Default::default(),
            permitted: AtomicBool::new(true),
            displays_on: AtomicBool::new(true),
            layout: Mutex::default(),
            encode_time,
        })
    }

    fn plan(&self, display_id: u32, plans: &[Plan]) {
        let mut all = self.plans.lock().unwrap();
        all.entry(display_id).or_default().extend(plans);
    }

    pub(crate) fn keep_silent(&self, id: u32) {
        self.plan(id, &[Plan::Silent; 8]);
    }

    pub(crate) async fn capture(&self, id: u32, n: usize) -> mpsc::Sender<CaptureEvent> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(tx) = self
                    .captures
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.display_id == id)
                    .nth(n - 1)
                    .map(|c| c.tx.clone())
                {
                    return tx;
                }
                self.capture_started.notified().await;
            }
        })
        .await
        .expect("capture did not start")
    }

    fn captures_of(&self, display_id: u32) -> usize {
        let captures = self.captures.lock().unwrap();
        captures
            .iter()
            .filter(|c| c.display_id == display_id)
            .count()
    }

    /// A picture from every capture of `display_id` there ever was, also from ended ones.
    fn late_picture(&self, display_id: u32, n: u64) {
        for (i, c) in self.captures.lock().unwrap().iter().enumerate() {
            if c.display_id == display_id {
                let _ = c.tx.try_send(picture(display_id, stamp(display_id, i, n)));
            }
        }
    }
}

struct SlowEncoder {
    size: (u32, u32),
    time: Duration,
}

impl VideoEncoder for SlowEncoder {
    fn is_hardware(&self) -> bool {
        true
    }
    fn dimensions(&self) -> (u32, u32) {
        self.size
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
        std::thread::sleep(self.time);
        Ok(Some(EncodedFrame {
            avcc_config: Some(vec![1, 66, 0, 30, 0xff, 0xe0, 0]),
            payload: vec![0, 0, 0, 2, 0x65, 0x88],
            is_keyframe: options.force_keyframe,
            hardware_encoded: true,
        }))
    }
}

impl PlatformBackend for Desk {
    fn platform_name(&self) -> &'static str {
        "test"
    }
    fn hardware_encoder_available(&self) -> bool {
        true
    }
    fn probe_permissions(&self) -> PermissionsState {
        PermissionsState {
            screen_recording: self.permitted.load(Ordering::SeqCst),
            accessibility: true,
        }
    }
    fn request_permission(&self, _permission: PermissionKind) -> (bool, PermissionsState) {
        (true, self.probe_permissions())
    }
    fn screen_saver_state(&self) -> ScreenSaverState {
        self.saver_probes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScreenSaverState::NotRunning)
    }
    fn close_screen_saver(&self) {
        self.saver_closed.store(true, Ordering::SeqCst);
    }
    fn list_displays(&self) -> Vec<DisplayInfo> {
        if !self.displays_on.load(Ordering::SeqCst) {
            return Vec::new();
        }
        if let Some(layout) = self.layout.lock().unwrap().as_ref() {
            return layout.clone();
        }
        // Of one size, so that the encoder stays the same one after a switch.
        [FIRST, SECOND]
            .into_iter()
            .enumerate()
            .map(|(index, id)| DisplayInfo {
                id,
                index: index as u8,
                name: format!("Display {id}"),
                width: 640,
                height: 360,
                scale_factor: 1.0,
                primary: index == 0,
            })
            .collect()
    }
    fn capture_state(&self, _: u32) -> Option<u64> {
        let state = self.capture_status.load(Ordering::SeqCst);
        (state != 0).then_some(state)
    }
    fn start_capture(
        &self,
        display_id: u32,
        _width: u32,
        _height: u32,
        _fps: u32,
        _local_cursor: bool,
        _cursor_images: bool,
    ) -> Result<(Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>), String> {
        let plan = self
            .plans
            .lock()
            .unwrap()
            .get_mut(&display_id)
            .and_then(VecDeque::pop_front);
        if !self.permitted.load(Ordering::SeqCst) || !self.displays_on.load(Ordering::SeqCst) {
            return Err("no capture".into());
        }
        if let Some(Plan::Slow(time)) = plan {
            std::thread::sleep(time);
        }
        let (tx, rx) = mpsc::channel(4);
        let mut captures = self.captures.lock().unwrap();
        let nth = captures.len();
        captures.push(Capture {
            display_id,
            tx: tx.clone(),
        });
        self.capture_started.notify_one();
        match plan {
            Some(Plan::Fails) => return Err("the display is not there yet".into()),
            Some(Plan::Silent) => {}
            Some(Plan::BlockedThenPicture) => {
                tx.try_send(CaptureEvent::Blocked).unwrap();
                tx.try_send(picture(display_id, stamp(display_id, nth, 1)))
                    .unwrap();
            }
            Some(Plan::Blocked) => tx.try_send(CaptureEvent::Blocked).unwrap(),
            Some(Plan::ShowsInstead(other)) => {
                let _ = tx.try_send(picture(other, stamp(other, nth, 0)));
            }
            Some(Plan::Slow(_)) | None => {
                let _ = tx.try_send(picture(display_id, stamp(display_id, nth, 0)));
            }
        }
        self.running.fetch_add(1, Ordering::SeqCst);
        let stream = DeskStream {
            running: self.running.clone(),
            capture_updates: self.capture_updates.clone(),
        };
        Ok((Box::new(stream), rx))
    }
    fn create_h264_encoder(
        &self,
        width: u32,
        height: u32,
        _fps: u32,
        _bitrate_bps: u32,
        _output: Option<mpsc::UnboundedSender<AsyncEncodedOutput>>,
    ) -> Option<Box<dyn VideoEncoder>> {
        Some(Box::new(SlowEncoder {
            size: (width, height),
            time: self.encode_time,
        }))
    }
    fn cursor_state(&self, _display_id: u32) -> Option<(f64, f64, bool, CursorShape)> {
        None
    }
    fn inject_input(
        &self,
        display_id: u32,
        event: &RemoteDesktopInputEvent,
        _map_primary_modifier: bool,
        _cursor_images: bool,
    ) -> InputResult {
        if let RemoteDesktopInputEvent::Key { code, action, .. } = event {
            if code == "ShiftLeft" {
                self.shift_held
                    .store(*action == rd_protocol::KeyAction::Down, Ordering::SeqCst);
            }
        }
        self.inputs
            .lock()
            .unwrap()
            .push((display_id, event.clone()));
        InputResult::Ok(None)
    }
    fn release_all_inputs(&self) {
        self.shift_held.store(false, Ordering::SeqCst);
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Ready,
    Paused(String),
    Resumed(u32, bool, u8, u32),
    /// `displays.changed`, with the display that is active now.
    Switched(u8),
    Notice(NoticeCode),
    Config(u8),
    /// The display index the packet names, whether it is a keyframe, and the picture's timestamp.
    Picture(u8, bool, u64),
}

struct Viewer {
    io: DuplexStream,
    bus: BusFrameDecoder,
    control: ControlMessageDecoder,
    video: VideoPacketDecoder,
    seen: Vec<Seen>,
    media: Vec<u32>,
    polls: mpsc::Sender<Vec<DisplayInfo>>,
}

impl Viewer {
    async fn open(desk: Arc<Desk>) -> Self {
        Self::open_in_mode(desk, SessionMode::View).await
    }

    async fn open_in_mode(desk: Arc<Desk>, mode: SessionMode) -> Self {
        Self::open_at(desk, mode, 0).await
    }

    async fn open_at(desk: Arc<Desk>, mode: SessionMode, display_index: u8) -> Self {
        let (polls, mut lists) = mpsc::channel::<Vec<DisplayInfo>>(1);
        let (client_io, io) = tokio::io::duplex(1 << 20);
        let mut client = StreamBusClient::from_async_stream(client_io);
        let mut sessions = SessionManager::new(desk, client.handle.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = client.events.recv() => {
                        let Some(event) = event else { break };
                        let done = matches!(event, BusEvent::Disconnected { .. });
                        sessions.handle_bus_event(event).await;
                        if done { break; }
                    }
                    Some(list) = lists.recv() => sessions.notify_displays_changed(&list).await,
                }
            }
        });
        let mut viewer = Self {
            io,
            bus: BusFrameDecoder::new(),
            control: ControlMessageDecoder::new(),
            video: VideoPacketDecoder::new(),
            seen: Vec::new(),
            media: Vec::new(),
            polls,
        };
        for (stream_id, channel) in [(CONTROL, "rd/control"), (VIDEO, "rd/video")] {
            let open = encode_open_payload(&OpenPayload {
                host_id: None,
                plugin_id: None,
                channel: channel.into(),
                init_window: Some(1 << 20),
                meta: Some(BTreeMap::from([("viewerId".into(), "v".into())])),
                peer_device_id: None,
                peer_device_name: None,
                via: None,
            })
            .unwrap();
            viewer.write(BusFrameType::Open, stream_id, open).await;
        }
        viewer
            .send(HostControlMessage::SessionStart {
                viewer_id: "v".into(),
                mode,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::H264,
                display_index,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
            })
            .await;
        viewer
    }

    /// Opened, with a picture of the first display on the screen.
    async fn watching(desk: Arc<Desk>) -> Self {
        let mut viewer = Self::open(desk).await;
        viewer
            .until("the first picture", |s| matches!(s, Seen::Picture(..)))
            .await;
        viewer
    }

    async fn write(&mut self, frame_type: BusFrameType, stream_id: u32, payload: Vec<u8>) {
        let frame = BusFrame {
            frame_type,
            stream_id,
            payload: Bytes::from(payload),
        };
        let wire = encode_bus_frame(&frame).unwrap();
        self.io.write_all(&wire).await.unwrap();
    }

    async fn send(&mut self, message: HostControlMessage) {
        let wire = encode_control_message(&message).unwrap();
        self.write(BusFrameType::Data, CONTROL, wire).await;
    }

    async fn select(&mut self, display_index: u8) {
        self.send(HostControlMessage::SessionSelectDisplay { display_index })
            .await;
    }

    /// The selection reply follows any earlier notices on the control stream.
    async fn select_and_wait(&mut self, index: u8) {
        self.select(index).await;
        self.until("the selection", |s| *s == Seen::Switched(index))
            .await;
    }

    /// Reads for up to `time`, or until `done` holds for something seen in this call. Pictures are
    /// acknowledged as a client does it.
    async fn read(&mut self, time: Duration, done: impl Fn(&Seen) -> bool) -> bool {
        let deadline = Instant::now() + time;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(read) = tokio::time::timeout(left, self.io.read(&mut buf)).await else {
                return false;
            };
            let from = self.seen.len();
            let mut acks = Vec::new();
            for frame in self.bus.push(&buf[..read.unwrap()]).unwrap() {
                if frame.frame_type != BusFrameType::Data {
                    continue;
                }
                if frame.stream_id == VIDEO {
                    for packet in self.video.push(&frame.payload).unwrap() {
                        let h = packet.header;
                        self.seen.push(match h.frame_kind {
                            FrameKind::H264Config => Seen::Config(h.display_index),
                            kind => {
                                acks.push(h.seq);
                                self.media.push(h.seq);
                                let key = kind == FrameKind::H264Key;
                                Seen::Picture(h.display_index, key, h.timestamp_us)
                            }
                        });
                    }
                    continue;
                }
                for message in self.control.push(&frame.payload).unwrap() {
                    match message {
                        PluginControlMessage::SessionReady { .. } => self.seen.push(Seen::Ready),
                        PluginControlMessage::CapturePaused { reason } => {
                            self.seen.push(Seen::Paused(reason))
                        }
                        PluginControlMessage::CaptureResumed {
                            seq,
                            locked,
                            display_index,
                            display_id,
                        } => self.seen.push(Seen::Resumed(
                            seq,
                            locked,
                            display_index.expect("resume index"),
                            display_id.expect("resume display"),
                        )),
                        PluginControlMessage::DisplaysChanged {
                            active_display_index,
                            ..
                        } => self.seen.push(Seen::Switched(active_display_index)),
                        PluginControlMessage::Notice { code, .. } => {
                            self.seen.push(Seen::Notice(code))
                        }
                        _ => {}
                    }
                }
            }
            for seq in acks {
                self.send(HostControlMessage::VideoAck {
                    seq,
                    decode_ms: None,
                    recv_at_us: None,
                    bytes: None,
                })
                .await;
            }
            if self.seen[from..].iter().any(&done) {
                return true;
            }
        }
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Seen) -> bool) {
        let found = self.read(Duration::from_secs(10), done).await;
        assert!(found, "never saw {what}: {:?}", self.seen);
    }

    async fn rest(&mut self, ms: u64) {
        self.read(Duration::from_millis(ms), |_| false).await;
    }

    /// What came after the last switch to `index`.
    fn after_switch(&self, index: u8) -> &[Seen] {
        let at = self.seen.iter().rposition(|s| *s == Seen::Switched(index));
        &self.seen[at.expect("a switch") + 1..]
    }

    fn notices(&self) -> Vec<NoticeCode> {
        let codes = self.seen.iter().filter_map(|s| match s {
            Seen::Notice(code) => Some(*code),
            _ => None,
        });
        codes.collect()
    }
}

fn is_picture_of(display_id: u32) -> impl Fn(&Seen) -> bool {
    move |s| matches!(s, Seen::Picture(_, _, ts) if display_of(*ts) == display_id)
}

/// Every picture is one of `display_id`, sent as `index`, and the first one starts the video anew.
fn assert_starts_with(seen: &[Seen], index: u8, display_id: u32) {
    let video: Vec<&Seen> = seen
        .iter()
        .filter(|s| matches!(s, Seen::Config(_) | Seen::Picture(..)))
        .collect();
    assert_eq!(video.first(), Some(&&Seen::Config(index)), "{seen:?}");
    assert!(matches!(video[1], Seen::Picture(_, true, _)), "{seen:?}");
    for s in video {
        if let Seen::Picture(shown_as, _, ts) = s {
            assert_eq!(
                (*shown_as, display_of(*ts)),
                (index, display_id),
                "{seen:?}"
            );
        }
    }
}

#[tokio::test]
async fn display_wait_returns_once_when_the_saver_clears_without_a_picture() {
    use NoticeCode::*;
    for (mode, saver, notice) in [
        (
            SessionMode::View,
            ScreenSaverState::Unprotected,
            ScreenSaverViewOnly,
        ),
        (
            SessionMode::Control,
            ScreenSaverState::Protected,
            ScreenSaverProtected,
        ),
    ] {
        let desk = Desk::new(Duration::ZERO);
        desk.saver_probes.lock().unwrap().push_back(saver);
        // Only the retry can report that the saver is gone. By then the first
        // capture's one-shot waiting event has already been consumed.
        desk.plan(FIRST, &[Plan::Blocked, Plan::Blocked]);
        let mut viewer = Viewer::open_in_mode(desk.clone(), mode).await;
        viewer
            .until("the second probe", |s| {
                *s == Seen::Notice(ScreenSaverCleared)
            })
            .await;
        let tx = desk.captures.lock().unwrap().last().unwrap().tx.clone();
        tx.send(CaptureEvent::Blocked).await.unwrap();
        desk.late_picture(FIRST, 1);
        viewer
            .until("the recovered display", is_picture_of(FIRST))
            .await;
        viewer.select_and_wait(0).await;
        assert!(!desk.saver_closed.load(Ordering::SeqCst));
        assert_eq!(
            viewer.notices(),
            [notice, ScreenSaverCleared, DisplayWaiting, DisplayReady],
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn display_wait_is_deferred_while_paused_and_ends_at_the_first_picture() {
    use NoticeCode::*;
    let desk = Desk::new(Duration::ZERO);
    desk.plan(SECOND, &[Plan::Silent, Plan::Silent]);
    let mut viewer = Viewer::watching(desk.clone()).await;
    viewer
        .send(HostControlMessage::VideoPause { paused: true })
        .await;
    viewer.select_and_wait(1).await;
    desk.capture(SECOND, 2).await;
    // Acknowledge all events through the retry while playback is still paused.
    viewer.select_and_wait(1).await;
    assert!(viewer.notices().is_empty());
    viewer
        .send(HostControlMessage::VideoPause { paused: false })
        .await;
    viewer
        .until("the wait", |s| *s == Seen::Notice(DisplayWaiting))
        .await;
    let tx = desk.captures.lock().unwrap().last().unwrap().tx.clone();
    desk.late_picture(SECOND, 1);
    viewer.until("the picture", is_picture_of(SECOND)).await;
    // An unchanged desktop can stay silent beyond the next retry deadline.
    assert!(tokio::time::timeout(Duration::from_secs(3), tx.closed())
        .await
        .is_err());
    viewer.select_and_wait(1).await;
    assert_eq!(desk.captures_of(SECOND), 2);
    assert_eq!(viewer.notices(), [DisplayWaiting, DisplayReady]);
}

#[tokio::test]
async fn display_wait_hidden_by_a_saver_does_not_follow_a_switch() {
    use NoticeCode::*;
    let desk = Desk::new(Duration::ZERO);
    desk.saver_probes
        .lock()
        .unwrap()
        .extend([ScreenSaverState::Unprotected, ScreenSaverState::Protected]);
    desk.plan(FIRST, &[Plan::Blocked, Plan::Blocked]);
    // Both events are ready before setup returns. The probe no longer races
    // a round trip to the test driver against the first-frame deadline.
    desk.plan(SECOND, &[Plan::BlockedThenPicture]);
    let mut viewer = Viewer::open(desk.clone()).await;
    viewer
        .until("the retry", |s| *s == Seen::Notice(ScreenSaverProtected))
        .await;
    viewer.select(1).await;
    viewer.until("the new picture", is_picture_of(SECOND)).await;
    viewer.select_and_wait(1).await;
    assert_eq!(
        viewer.notices(),
        [
            ScreenSaverViewOnly,
            ScreenSaverProtected,
            ScreenSaverCleared
        ]
    );
}

#[tokio::test]
async fn a_display_that_is_still_waking_up_is_waited_for_without_the_old_picture() {
    let desk = Desk::new(Duration::ZERO);
    desk.plan(SECOND, &[Plan::Fails, Plan::Silent]);
    let mut viewer = Viewer::watching(desk.clone()).await;
    let switched_at = Instant::now();
    viewer.select(1).await;
    viewer
        .until("the switch", |s| *s == Seen::Switched(1))
        .await;
    // A client without a picture asks for a keyframe, which repeats the last picture there is.
    viewer.send(HostControlMessage::VideoRequestKeyframe).await;
    viewer
        .until("the wait", |s| {
            *s == Seen::Notice(NoticeCode::DisplayWaiting)
        })
        .await;
    let waited = switched_at.elapsed();
    assert!(
        waited >= Duration::from_millis(950),
        "told after {waited:?}"
    );
    viewer.send(HostControlMessage::VideoRequestKeyframe).await;
    viewer
        .until("the second display", is_picture_of(SECOND))
        .await;
    viewer.rest(200).await;

    assert_starts_with(viewer.after_switch(1), 1, SECOND);
    assert_eq!(
        viewer.notices(),
        [NoticeCode::DisplayWaiting, NoticeCode::DisplayReady]
    );
    assert_eq!(desk.captures_of(SECOND), 3);
    assert_eq!(desk.running.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pictures_of_the_old_display_that_come_late_are_left_out() {
    // One picture is still in the encoder, and others are still delivered, after the switch.
    let desk = Desk::new(Duration::from_millis(150));
    desk.plan(SECOND, &[Plan::Slow(Duration::from_millis(400))]);
    let mut viewer = Viewer::watching(desk.clone()).await;
    desk.late_picture(FIRST, 1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    viewer.select(1).await;
    viewer
        .until("the switch", |s| *s == Seen::Switched(1))
        .await;
    desk.late_picture(FIRST, 2);
    viewer.rest(100).await;
    desk.late_picture(FIRST, 3);
    viewer
        .until("the second display", is_picture_of(SECOND))
        .await;
    desk.late_picture(FIRST, 4);
    viewer.rest(300).await;

    assert_starts_with(viewer.after_switch(1), 1, SECOND);
    assert_eq!(viewer.notices(), []);
}

#[tokio::test]
async fn another_display_never_stands_in_for_the_chosen_one() {
    let desk = Desk::new(Duration::ZERO);
    desk.plan(SECOND, &[Plan::ShowsInstead(FIRST)]);
    let mut viewer = Viewer::watching(desk.clone()).await;
    viewer.select(1).await;
    viewer
        .until("the second display", is_picture_of(SECOND))
        .await;

    assert_starts_with(viewer.after_switch(1), 1, SECOND);
    assert_eq!(desk.captures_of(SECOND), 2);
}

#[tokio::test]
async fn two_quick_switches_end_on_the_last_display() {
    let desk = Desk::new(Duration::ZERO);
    desk.plan(SECOND, &[Plan::Slow(Duration::from_millis(300))]);
    let mut viewer = Viewer::watching(desk.clone()).await;
    viewer.select(1).await;
    viewer.select(0).await;
    viewer
        .until("the switch", |s| *s == Seen::Switched(0))
        .await;
    viewer
        .until("the first display", is_picture_of(FIRST))
        .await;
    desk.late_picture(SECOND, 1);
    viewer.rest(1_200).await;

    let after = viewer.after_switch(0);
    assert_starts_with(after, 0, FIRST);
    // A picture taken after the switch back, not the one from before both switches.
    let old = |s: &Seen| matches!(s, Seen::Picture(_, _, ts) if *ts < stamp(FIRST, 1, 0));
    assert!(!after.iter().any(old), "{after:?}");
    assert_eq!(viewer.notices(), []);
    assert_eq!(desk.running.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_missing_permission_and_a_computer_without_displays_are_still_told_apart_from_a_wait() {
    let desk = Desk::new(Duration::ZERO);
    desk.permitted.store(false, Ordering::SeqCst);
    let mut viewer = Viewer::open(desk).await;
    viewer.rest(1_300).await;
    assert_eq!(viewer.notices(), [NoticeCode::PermissionLost]);

    let desk = Desk::new(Duration::ZERO);
    desk.displays_on.store(false, Ordering::SeqCst);
    let mut viewer = Viewer::open(desk).await;
    viewer.rest(1_300).await;
    assert_eq!(viewer.notices(), [NoticeCode::PermissionLost]);
}

#[tokio::test]
async fn resuming_at_an_app_rate_replays_the_pending_picture() {
    use rd_protocol::control::VideoRate;

    let desk = Desk::new(Duration::ZERO);
    let mut viewer = Viewer::watching(desk.clone()).await;
    viewer
        .send(HostControlMessage::VideoRate(VideoRate::App {
            bitrate_bps: 1_000_000,
            fps: 1,
        }))
        .await;
    viewer.send(HostControlMessage::VideoRequestKeyframe).await;
    viewer
        .until("the first frame at 1 fps", is_picture_of(FIRST))
        .await;

    // Wait for the viewer loop to take the last picture before pausing it.
    let tx = desk.captures.lock().unwrap()[0].tx.clone();
    desk.late_picture(FIRST, 1);
    drop(
        tokio::time::timeout(Duration::from_secs(1), tx.reserve_many(tx.max_capacity()))
            .await
            .unwrap()
            .unwrap(),
    );
    viewer
        .send(HostControlMessage::VideoPause { paused: true })
        .await;
    viewer
        .send(HostControlMessage::VideoPause { paused: false })
        .await;
    viewer
        .until("the resumed picture", is_picture_of(FIRST))
        .await;
    assert_eq!(
        viewer.seen.last(),
        Some(&Seen::Picture(0, true, stamp(FIRST, 0, 1)))
    );
}

#[tokio::test]
async fn app_rate_changes_leave_capture_at_the_preset_fps() {
    use rd_protocol::control::VideoRate;

    let desk = Desk::new(Duration::ZERO);
    let mut viewer = Viewer::watching(desk.clone()).await;
    viewer
        .send(HostControlMessage::SessionSetQuality {
            quality: QualityPreset::Auto,
        })
        .await;
    for fps in [60, 30, 24, 15, 0, 15, 24, 30, 60, 15] {
        viewer
            .send(HostControlMessage::VideoRate(VideoRate::App {
                bitrate_bps: 1_000_000,
                fps,
            }))
            .await;
    }
    viewer
        .send(HostControlMessage::SessionSetLocalCursor {
            local_cursor: false,
        })
        .await;
    viewer
        .send(HostControlMessage::SessionSetQuality {
            quality: QualityPreset::Smooth,
        })
        .await;
    // Selecting the current display acknowledges all preceding commands.
    viewer.select(0).await;
    viewer
        .until("the switch", |s| *s == Seen::Switched(0))
        .await;
    // Only the two presets, cursor change and display selection update capture.
    assert_eq!(*desk.capture_updates.lock().unwrap(), [60, 60, 30, 30]);
}

#[tokio::test]
async fn legacy_host_keeps_v1_video_across_lock_sleep_and_unlock() {
    let desk = Desk::new(Duration::from_millis(20));
    desk.capture_status.store(256, Ordering::SeqCst);
    let mut viewer = Viewer::open_in_mode(desk.clone(), SessionMode::Control).await;
    for (n, locked) in [false, true, true, false].into_iter().enumerate() {
        if n > 0 {
            let (pending, reason) = [(0, ""), (2, "locked"), (4, "sleep"), (3, "unlocked")][n];
            let base = (n as u64 + 1) * 256;
            desk.capture_status.store(base + pending, Ordering::SeqCst);
            viewer
                .until("a pause", |s| matches!(s, Seen::Paused(r) if r == reason))
                .await;
            viewer.seen.clear();
            desk.late_picture(FIRST, 9);
            viewer.send(HostControlMessage::VideoRequestKeyframe).await;
            viewer
                .send(HostControlMessage::Input {
                    event: RemoteDesktopInputEvent::Text { text: "x".into() },
                })
                .await;
            viewer.rest(100).await;
            assert!(desk.inputs.lock().unwrap().is_empty());
            assert!(!viewer.seen.iter().any(is_picture_of(FIRST)));
            desk.capture_status
                .store(base + u64::from(locked), Ordering::SeqCst);
        }
        viewer
            .until(
                "a restart",
                |s| matches!(s, Seen::Resumed(_, l, ..) if *l == locked),
            )
            .await;
        if !viewer.seen.iter().any(is_picture_of(FIRST)) {
            viewer
                .until("the first picture", is_picture_of(FIRST))
                .await;
        }
        assert_starts_with(&viewer.seen, 0, FIRST);
        assert!(viewer.seen.contains(&Seen::Resumed(
            *viewer.media.last().unwrap(),
            locked,
            0,
            FIRST,
        )));
        assert!(viewer
            .seen
            .contains(&Seen::Picture(0, true, stamp(FIRST, n, 0))));
        viewer.seen.clear();
    }
    assert_eq!(desk.captures_of(FIRST), 4);
    assert!(viewer.media.windows(2).all(|pair| pair[1] > pair[0]));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Renumber,
    Select,
    Replace,
}

// The capture worker sees the physical layout independently of the host's periodic poll.
async fn checked_display_change(change: Change, poll_first: bool) {
    let desk = Desk::new(Duration::from_millis(10));
    desk.capture_status.store(256, Ordering::SeqCst);
    let old_index = u8::from(change == Change::Renumber);
    let old_id = if old_index == 1 { SECOND } else { FIRST };
    let index = u8::from(change == Change::Select);
    let mut viewer = Viewer::open_at(desk.clone(), SessionMode::Control, old_index).await;
    viewer
        .until("initial resume", |s| matches!(s, Seen::Resumed(..)))
        .await;
    assert_starts_with(&viewer.seen, old_index, old_id);
    let previous = desk.capture(old_id, 1).await;
    let mut layout = desk.list_displays();
    if change == Change::Select {
        // The host polls a new name for the other display without moving it.
        layout[1].name = "Second".into();
    } else {
        layout.remove(0);
        layout[0].index = 0;
        layout[0].primary = true;
    }
    *desk.layout.lock().unwrap() = Some(layout.clone());
    viewer.seen.clear();
    viewer.media.clear();
    if poll_first {
        viewer.polls.send(layout.clone()).await.unwrap();
        viewer
            .until("the new display list", |s| *s == Seen::Switched(0))
            .await;
    }
    match change {
        Change::Renumber if !poll_first => {
            // The monitor requests a new stream before the next global list.
            desk.capture_status.store(512, Ordering::SeqCst);
        }
        Change::Select => viewer.select(1).await,
        Change::Replace if !poll_first => {
            // A selection from the previous list names the replacement by its former index.
            viewer.select(1).await;
        }
        _ => {}
    }
    if !viewer.seen.iter().any(|s| matches!(s, Seen::Resumed(..))) {
        viewer
            .until("the first resumed picture", |s| matches!(s, Seen::Resumed(..)))
            .await;
    }
    let paused = viewer
        .seen
        .iter()
        .position(|s| matches!(s, Seen::Paused(_)))
        .expect("a pause before the new picture");
    let first = &viewer.seen[paused..];
    assert_starts_with(first, index, SECOND);
    assert!(first.contains(&Seen::Picture(index, true, stamp(SECOND, 1, 0))));
    let earlier = viewer.seen[..paused]
        .iter()
        .filter(|s| matches!(s, Seen::Picture(..)))
        .count();
    assert!(first.contains(&Seen::Resumed(viewer.media[earlier], false, index, SECOND)));

    if !poll_first {
        let before_poll = stamp(SECOND, 1, 1);
        desk.late_picture(SECOND, 1);
        viewer
            .until("a picture before the poll", |s| {
                matches!(s, Seen::Picture(_, _, ts) if *ts == before_poll)
            })
            .await;
        viewer.polls.send(layout).await.unwrap();
        viewer
            .until("the matching poll", |s| *s == Seen::Switched(index))
            .await;
    }

    assert!(previous.is_closed());
    assert!(previous
        .try_send(picture(old_id, stamp(old_id, 0, 9)))
        .is_err());
    let next = stamp(SECOND, 1, 2);
    desk.late_picture(SECOND, 2);
    viewer
        .until("a picture after the poll", |s| {
            matches!(s, Seen::Picture(_, _, ts) if *ts == next)
        })
        .await;
    viewer.rest(100).await;
    let after = &viewer.seen[paused..];
    assert_starts_with(after, index, SECOND);
    assert!(after.iter().all(|s| match s {
        Seen::Config(i) => *i == index,
        Seen::Picture(_, _, ts) => *ts >= stamp(SECOND, 1, 0),
        _ => true,
    }));
    assert_eq!(
        after.iter().filter(|s| matches!(s, Seen::Paused(_))).count(),
        1
    );
    assert_eq!(
        after.iter().filter(|s| matches!(s, Seen::Resumed(..))).count(),
        1
    );
    assert_eq!(desk.captures.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn same_display_new_index_poll_first() {
    checked_display_change(Change::Renumber, true).await;
}

#[tokio::test]
async fn same_display_new_index_capture_first() {
    checked_display_change(Change::Renumber, false).await;
}

#[tokio::test]
async fn selected_display_poll_first() {
    checked_display_change(Change::Select, true).await;
}

#[tokio::test]
async fn selected_display_capture_first() {
    checked_display_change(Change::Select, false).await;
}

#[tokio::test]
async fn same_index_new_display_poll_first() {
    checked_display_change(Change::Replace, true).await;
}

#[tokio::test]
async fn same_index_new_display_capture_first() {
    checked_display_change(Change::Replace, false).await;
}
