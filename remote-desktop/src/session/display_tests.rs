//! One command slot per viewer makes the order of display polls and queue drains explicit.
use super::*;
use crate::display_switch_tests::Desk;
use rd_ipc::StreamBusClient;
use rd_protocol::{MouseButton, MouseButtonAction};

fn setup() -> (SessionManager, Vec<DisplayInfo>) {
    let desk = Desk::new(Duration::ZERO);
    let displays = desk.list_displays();
    let (io, _peer) = tokio::io::duplex(1024);
    let manager = SessionManager::new(desk, StreamBusClient::from_async_stream(io).handle);
    (manager, displays)
}

fn attach(
    manager: &mut SessionManager,
    key: &str,
    displays: &[DisplayInfo],
) -> mpsc::Receiver<SessionCommand> {
    let (cmd_tx, rx) = mpsc::channel(1);
    let viewer = RunningViewer {
        cmd_tx,
        ack_tx: mpsc::channel(1).0,
        input_tx: mpsc::channel(1).0,
        input_state: Arc::new(Mutex::new(InputRoutingState::new(
            SessionMode::View,
            displays.to_vec(),
            0,
            true,
        ))),
        control_stream_id: 2,
        video_stream_id: 4,
    };
    manager.running.insert(key.into(), viewer);
    rx
}

fn take_list(rx: &mut mpsc::Receiver<SessionCommand>) -> Vec<DisplayInfo> {
    let SessionCommand::DisplaysChanged(displays) = rx.try_recv().expect("missing display list")
    else {
        panic!("expected a display list");
    };
    displays
}

#[tokio::test]
async fn display_poll_retries_only_the_viewer_that_missed_the_list() {
    let (mut manager, displays) = setup();
    let mut busy = attach(&mut manager, "busy", &[]);
    let mut free = attach(&mut manager, "free", &[]);
    drop(attach(&mut manager, "closed", &[]));
    let blocked = &manager.running["busy"];
    let slot = blocked.cmd_tx.try_reserve().unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        manager.notify_displays_changed(&displays),
    )
    .await
    .unwrap();
    assert_eq!(take_list(&mut free), displays);
    drop(slot);
    manager.notify_displays_changed(&displays).await;
    assert_eq!(take_list(&mut busy), displays);
    assert_eq!(blocked.input_state.lock().unwrap().displays, displays);
    let closed = &manager.running["closed"].input_state;
    assert!(closed.lock().unwrap().displays.is_empty());
    manager.notify_displays_changed(&displays).await;
    assert!(free.try_recv().is_err() && busy.try_recv().is_err());
}

#[tokio::test]
async fn display_poll_skips_obsolete_lists_and_preserves_the_selection() {
    let (mut manager, a) = setup();
    let b = &a[..1];
    let mut c = a.clone();
    c[0].width *= 2;
    let mut rx = attach(&mut manager, "v", &a);
    let select = HostControlMessage::SessionSelectDisplay { display_index: 1 };
    manager.dispatch_control_message("v", 2, select).await;
    let state = &manager.running["v"].input_state;

    // A -> B -> A while the selection occupies the only slot.
    manager.notify_displays_changed(b).await;
    assert_eq!(state.lock().unwrap().active_display_id(), Some(a[1].id));
    assert!(matches!(rx.try_recv(), Ok(SessionCommand::Control(_))));
    manager.notify_displays_changed(&a).await;
    assert!(rx.try_recv().is_err());

    // A -> B -> C, with repeated polls while full. Only C should get through.
    let slot = manager.running["v"].cmd_tx.try_reserve().unwrap();
    for list in [b, &c, &c] {
        manager.notify_displays_changed(list).await;
    }
    drop(slot);
    manager.notify_displays_changed(&c).await;
    assert_eq!(take_list(&mut rx), c);
    assert_eq!(state.lock().unwrap().active_display_id(), Some(c[1].id));
    manager.notify_displays_changed(&c).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn display_poll_keeps_the_latest_selection_behind_a_queued_list() {
    let (mut manager, displays) = setup();
    let mut rx = attach(&mut manager, "v", &[]);
    manager.notify_displays_changed(&displays).await;
    for display_index in [0, 1] {
        let select = HostControlMessage::SessionSelectDisplay { display_index };
        manager.dispatch_control_message("v", 2, select).await;
    }
    let state = &manager.running["v"].input_state;
    assert_eq!(
        state.lock().unwrap().active_display_id(),
        Some(displays[0].id)
    );
    assert_eq!(take_list(&mut rx), displays);
    manager.notify_displays_changed(&displays).await;
    assert!(matches!(
        rx.try_recv(),
        Ok(SessionCommand::Control(
            HostControlMessage::SessionSelectDisplay { display_index: 1 }
        ))
    ));
    assert_eq!(
        state.lock().unwrap().active_display_id(),
        Some(displays[1].id)
    );
    manager.notify_displays_changed(&displays).await;
    assert!(rx.try_recv().is_err());
}

fn click(action: MouseButtonAction) -> HostControlMessage {
    HostControlMessage::Input {
        event: RemoteDesktopInputEvent::MouseButton {
            button: MouseButton::Left,
            action,
            x: Some(0.2),
            y: Some(0.4),
            modifiers: vec![],
            clicks: None,
        },
    }
}

fn select(display_index: u8) -> HostControlMessage {
    HostControlMessage::SessionSelectDisplay { display_index }
}

fn mode(mode: SessionMode) -> HostControlMessage {
    HostControlMessage::SessionSetMode { mode }
}

// Start either consumer only when its backlog is ready. The bus is in memory
// and the recording desk never calls the platform's input or capture APIs.
struct ViewerQueues {
    manager: SessionManager,
    desk: Arc<Desk>,
    displays: Vec<DisplayInfo>,
    commands: Option<mpsc::Receiver<SessionCommand>>,
    inputs: Option<mpsc::Receiver<InputTaskCommand>>,
    tx: mpsc::Sender<PluginControlMessage>,
    output: mpsc::Receiver<PluginControlMessage>,
    written: tokio::sync::watch::Sender<u64>,
    peer: tokio::io::DuplexStream,
}

impl ViewerQueues {
    async fn new() -> Self {
        let desk = Desk::new(Duration::ZERO);
        let displays = desk.list_displays();
        let (io, peer) = tokio::io::duplex(1 << 16);
        let bus = StreamBusClient::from_async_stream(io).handle;
        bus.accept_stream(4, VIDEO_RECV_WINDOW, VIDEO_RECV_WINDOW)
            .await
            .unwrap();
        let mut manager = SessionManager::new(desk.clone(), bus);
        let commands = attach(&mut manager, "v", &displays);
        let viewer = manager.running.get_mut("v").unwrap();
        let (input_tx, inputs) = mpsc::channel(8);
        viewer.input_tx = input_tx;
        viewer.input_state.lock().unwrap().mode = SessionMode::Control;
        let (tx, output) = mpsc::channel(1);
        Self {
            manager,
            desk,
            displays,
            commands: Some(commands),
            inputs: Some(inputs),
            tx,
            output,
            written: tokio::sync::watch::channel(0).0,
            peer,
        }
    }

    async fn send(&mut self, msg: HostControlMessage) {
        self.manager.dispatch_control_message("v", 2, msg).await;
    }

    fn start_inputs(&mut self) {
        self.manager.start_input_thread(
            self.inputs.take().unwrap(),
            &self.manager.running["v"].input_state,
            false,
            &CursorSender::new(self.tx.clone(), false),
            &self.tx,
        );
    }

    async fn drain_inputs(&self) {
        self.drain_viewer("v").await;
    }

    async fn drain_viewer(&self, key: &str) {
        drain_worker(&self.manager.running[key]).await;
    }

    fn start_video(&mut self) -> tokio::task::JoinHandle<()> {
        let viewer = self.manager.running.get_mut("v").unwrap();
        let (ack_tx, ack_rx) = mpsc::channel(1);
        viewer.ack_tx = ack_tx;
        tokio::spawn(run_viewer_loop(
            self.desk.clone(),
            self.manager.bus.clone(),
            4,
            self.displays.clone(),
            0,
            StartParams {
                viewer_id: "v".into(),
                mode: SessionMode::Control,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::Jpeg,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
            },
            self.commands.take().unwrap(),
            ack_rx,
            self.written.subscribe(),
            None,
            self.tx.clone(),
            CursorSender::new(self.tx.clone(), false),
            viewer.input_tx.clone(),
            viewer.input_state.clone(),
        ))
    }

    async fn drain_commands(&self) {
        let tx = &self.manager.running["v"].cmd_tx;
        tokio::time::timeout(Duration::from_secs(5), async {
            tx.send(SessionCommand::Control(mode(SessionMode::Control)))
                .await
                .unwrap();
            drop(tx.reserve().await.unwrap());
        })
        .await
        .expect("a full control output blocked the video loop");
    }

    async fn take_update(&mut self) -> Option<PluginControlMessage> {
        // Cross the command barrier again after freeing output capacity.
        self.drain_commands().await;
        self.output
            .try_recv()
            .ok()
            .filter(|msg| !matches!(msg, PluginControlMessage::SessionStats { .. }))
    }

    // Tests that begin with held keys or queued clicks start on a known picture.
    fn watching_first(&self) {
        self.manager.running["v"]
            .input_state
            .lock()
            .unwrap()
            .shown_id = Some(self.displays[0].id);
    }

    async fn finish_switch(&mut self, expected: u8) {
        assert!(matches!(
            self.output.try_recv(),
            Ok(PluginControlMessage::SessionReady { .. })
        ));
        self.written.send_replace(1);
        let next = tokio::time::timeout(Duration::from_secs(5), self.output.recv())
            .await
            .unwrap();
        assert!(
            matches!(next, Some(PluginControlMessage::DisplaysChanged { active_display_index, .. }) if active_display_index == expected)
        );
        // The writer has taken the message but has not finished writing it.
        self.drain_commands().await;
        assert!(self.manager.running["v"]
            .input_state
            .lock()
            .unwrap()
            .route()
            .is_none());
        self.written.send_replace(2);
        let picture = self.read_picture().await;
        assert_eq!(
            (picture.display_index, picture.frame_kind),
            (expected, FrameKind::JpegFrame)
        );
    }

    async fn read_picture(&mut self) -> VideoFrameHeader {
        use tokio::io::AsyncReadExt;
        let mut buf = [0; 8192];
        let mut bus = rd_ipc::BusFrameDecoder::new();
        let mut video = rd_protocol::VideoPacketDecoder::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let n = self.peer.read(&mut buf).await.unwrap();
                assert_ne!(n, 0);
                for frame in bus.push(&buf[..n]).unwrap() {
                    if frame.frame_type == rd_ipc::BusFrameType::Data {
                        if let Some(packet) = video.push(&frame.payload).unwrap().first() {
                            assert!(packet.payload.starts_with(&[0xff, 0xd8]));
                            assert!(packet.payload.ends_with(&[0xff, 0xd9]));
                            return packet.header;
                        }
                    }
                }
            }
        })
        .await
        .expect("no picture sent")
    }
}

#[tokio::test]
async fn rapid_return_does_not_click_the_intermediate_display() {
    let mut q = ViewerQueues::new().await;
    q.send(select(1)).await;
    q.send(select(0)).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.start_inputs();
    q.drain_inputs().await;
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);

    // Even a sent B picture cannot unblock a click while A is pending.
    q.start_video();
    q.read_picture().await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);
    q.manager.notify_displays_changed(&q.displays).await;
    q.read_picture().await;
    q.finish_switch(0).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap()[0].0, q.displays[0].id);
}

#[tokio::test]
async fn queued_click_is_not_redirected_or_replayed_after_switching_back() {
    let mut q = ViewerQueues::new().await;
    q.watching_first();
    q.send(click(MouseButtonAction::Click)).await;
    q.send(select(1)).await;
    q.start_video();
    q.read_picture().await;
    q.send(select(0)).await;
    q.read_picture().await;
    q.start_inputs();
    q.drain_inputs().await;
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);
    q.finish_switch(0).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap()[0].0, q.displays[0].id);
}

#[tokio::test]
async fn revoking_and_restoring_control_invalidates_queued_input() {
    let mut q = ViewerQueues::new().await;
    q.watching_first();
    q.send(click(MouseButtonAction::Click)).await;
    q.send(mode(SessionMode::View)).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.send(mode(SessionMode::Control)).await;
    q.start_inputs();
    q.drain_inputs().await;
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);
}

#[tokio::test]
async fn switching_releases_held_inputs_and_waits_for_the_target_picture() {
    let mut q = ViewerQueues::new().await;
    q.watching_first();
    let target = q.displays[1].id;
    q.desk.keep_silent(target);
    q.start_inputs();
    q.send(HostControlMessage::Input {
        event: RemoteDesktopInputEvent::Key {
            code: "ShiftLeft".into(),
            action: rd_protocol::KeyAction::Down,
            modifiers: vec![],
        },
    })
    .await;
    q.send(click(MouseButtonAction::Down)).await;
    q.drain_inputs().await;
    q.send(select(1)).await;
    q.start_video();
    let capture = q.desk.capture(target, 1).await;
    q.send(click(MouseButtonAction::Up)).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap().len(), 2);
    assert_eq!(q.desk.releases.load(Ordering::SeqCst), 1);
    capture
        .send(crate::display_switch_tests::picture(target, 1))
        .await
        .unwrap();
    let early = q.read_picture().await;
    q.send(HostControlMessage::VideoAck {
        seq: early.seq,
        decode_ms: None,
        recv_at_us: None,
        bytes: None,
    })
    .await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(
        q.desk.inputs.lock().unwrap().len(),
        2,
        "clicked before the display notice"
    );
    q.finish_switch(1).await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap()[2].0, target);
}

#[tokio::test]
async fn a_new_selection_uses_the_latest_poll_even_if_the_list_did_not_fit() {
    let (mut manager, mut list) = setup();
    let mut rx = attach(&mut manager, "v", &list);
    let tx = manager.running["v"].cmd_tx.clone();
    let full = tx.try_reserve().unwrap();
    manager.dispatch_control_message("v", 2, select(1)).await;
    list.push(DisplayInfo {
        index: 2,
        id: 33,
        ..list[0].clone()
    });
    manager.notify_displays_changed(&list).await;
    manager.dispatch_control_message("v", 2, select(2)).await;
    // Reuse the old index for B and move C before the queue drains.
    list[1].index = 2;
    list[2].index = 1;
    drop(full);
    manager.notify_displays_changed(&list).await;
    assert_eq!(take_list(&mut rx), list);
    manager.notify_displays_changed(&list).await;
    let SessionCommand::Control(sent) = rx.try_recv().unwrap() else {
        panic!("missing selection")
    };
    assert_eq!(sent, select(1));
    manager.notify_displays_changed(&list).await;
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn removed_or_invalid_selections_never_replay() {
    for remove in [true, false] {
        let (mut manager, list) = setup();
        let mut rx = attach(&mut manager, "v", &list);
        let tx = manager.running["v"].cmd_tx.clone();
        let full = tx.try_reserve().unwrap();
        manager.dispatch_control_message("v", 2, select(1)).await;
        if remove {
            manager.notify_displays_changed(&list[..1]).await;
        } else {
            manager.dispatch_control_message("v", 2, select(99)).await;
        }
        drop(full);
        manager.notify_displays_changed(&list).await;
        assert!(
            rx.try_recv().is_err(),
            "replayed obsolete selection, removed={remove}"
        );
    }
}

#[tokio::test]
async fn full_output_retries_only_the_latest_list_and_selection() {
    let mut q = ViewerQueues::new().await;
    q.start_video();
    q.drain_commands().await;
    // SessionReady occupies the only slot.
    let mut list = q.displays.clone();
    list.swap(0, 1);
    list[0].index = 0;
    list[1].index = 1;
    q.manager.notify_displays_changed(&list).await;
    q.drain_commands().await;
    q.send(select(0)).await;
    q.drain_commands().await;
    assert!(matches!(
        q.output.try_recv(),
        Ok(PluginControlMessage::SessionReady { .. })
    ));
    assert_eq!(
        q.take_update().await,
        Some(PluginControlMessage::DisplaysChanged {
            displays: list,
            active_display_index: 0,
        })
    );
    assert_eq!(q.take_update().await, None);
}

#[tokio::test]
async fn full_output_retries_waiting_without_another_probe() {
    let mut q = ViewerQueues::new().await;
    let id = q.displays[0].id;
    q.desk.keep_silent(id);
    q.start_video();
    // The second setup starts only after the one-shot wait, with SessionReady still queued.
    q.desk.capture(id, 2).await;
    q.drain_commands().await;
    assert!(matches!(
        q.output.try_recv(),
        Ok(PluginControlMessage::SessionReady { .. })
    ));
    let waiting = q.take_update().await;
    assert!(
        matches!(
            waiting,
            Some(PluginControlMessage::Notice {
                code: NoticeCode::DisplayWaiting,
                ..
            })
        ),
        "{waiting:?}"
    );
    assert_eq!(q.take_update().await, None);
}

#[tokio::test]
async fn full_output_retries_ready_even_on_a_static_desktop() {
    let mut q = ViewerQueues::new().await;
    let id = q.displays[0].id;
    q.desk.keep_silent(id);
    q.start_video();
    let waiting = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(msg) = q.output.recv().await {
            if let PluginControlMessage::Notice { code, .. } = msg {
                return code;
            }
        }
        panic!("control stream ended")
    })
    .await
    .unwrap();
    assert_eq!(waiting, NoticeCode::DisplayWaiting);
    // The current-thread runtime cannot refill this slot until we yield.
    let tx = q.tx.clone();
    let full = tx.try_reserve().unwrap();
    let capture = q.desk.capture(id, 2).await;
    capture
        .send(crate::display_switch_tests::picture(id, 1))
        .await
        .unwrap();
    q.read_picture().await;
    drop(full);
    let ready = q.take_update().await;
    assert!(
        matches!(
            ready,
            Some(PluginControlMessage::Notice {
                code: NoticeCode::DisplayReady,
                ..
            })
        ),
        "{ready:?}"
    );
    assert_eq!(q.take_update().await, None);
}

#[tokio::test]
async fn closed_output_ends_a_viewer_with_pending_updates() {
    let mut q = ViewerQueues::new().await;
    let task = q.start_video();
    q.send(select(1)).await;
    q.drain_commands().await;
    q.output.close();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("viewer retried a closed output")
        .unwrap();
}

#[tokio::test]
async fn reused_index_targets_the_id_from_the_missed_poll() {
    let mut q = ViewerQueues::new().await;
    let mut list = q.displays.clone();
    list[1].index = 2;
    list.push(DisplayInfo {
        index: 1,
        id: 33,
        ..list[1].clone()
    });
    let tx = q.manager.running["v"].cmd_tx.clone();
    let full = tx.try_reserve().unwrap();
    q.manager.notify_displays_changed(&list).await;
    q.send(select(1)).await;
    drop(full);
    q.manager.notify_displays_changed(&list).await;
    q.start_video();
    q.read_picture().await;
    q.manager.notify_displays_changed(&list).await;
    q.read_picture().await;
    q.finish_switch(1).await;
    q.start_inputs();
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap()[0].0, 33);
}

#[tokio::test]
async fn empty_list_cannot_route_input_to_a_placeholder() {
    let mut q = ViewerQueues::new().await;
    q.start_video();
    q.manager.notify_displays_changed(&[]).await;
    q.drain_commands().await;
    q.send(click(MouseButtonAction::Click)).await;
    q.start_inputs();
    q.drain_inputs().await;
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);
}

#[tokio::test]
async fn disconnect_revokes_input_ahead_of_queued_clicks() {
    let mut q = ViewerQueues::new().await;
    q.watching_first();
    q.send(click(MouseButtonAction::Click)).await;
    let viewer = &q.manager.running["v"];
    let state = viewer.input_state.clone();
    let tx = viewer.input_tx.clone();
    q.manager.disconnect_all().await;
    q.manager.start_input_thread(
        q.inputs.take().unwrap(),
        &state,
        false,
        &CursorSender::new(q.tx.clone(), false),
        &q.tx,
    );
    tokio::time::timeout(Duration::from_secs(5), tx.closed())
        .await
        .unwrap();
    assert_eq!(*q.desk.inputs.lock().unwrap(), []);
}

#[tokio::test]
async fn an_unsent_wait_does_not_outlive_its_target() {
    let mut q = ViewerQueues::new().await;
    let id = q.displays[0].id;
    q.desk.keep_silent(id);
    q.start_video();
    q.desk.capture(id, 2).await;
    q.send(select(1)).await;
    q.read_picture().await;
    assert!(matches!(
        q.output.try_recv(),
        Ok(PluginControlMessage::SessionReady { .. })
    ));
    assert_eq!(
        q.take_update().await,
        Some(PluginControlMessage::DisplaysChanged {
            displays: q.displays.clone(),
            active_display_index: 1,
        })
    );
    assert_eq!(q.take_update().await, None);
}

#[tokio::test]
async fn initial_input_waits_for_a_picture_even_after_an_ack() {
    let mut q = ViewerQueues::new().await;
    q.start_inputs();
    q.send(HostControlMessage::VideoAck {
        seq: 1,
        decode_ms: None,
        recv_at_us: None,
        bytes: None,
    })
    .await;
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert!(q.desk.inputs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_wait_hidden_by_a_saver_is_sent_again_after_it_clears() {
    let (tx, mut rx) = mpsc::channel(1);
    let mut updates = DisplayUpdates::default();
    for code in [
        NoticeCode::DisplayWaiting,
        NoticeCode::ScreenSaverProtected,
        NoticeCode::ScreenSaverCleared,
        NoticeCode::DisplayWaiting,
        NoticeCode::DisplayReady,
    ] {
        match code {
            NoticeCode::DisplayWaiting => updates.check_wait(true),
            NoticeCode::DisplayReady => updates.captured(),
            _ => {
                updates.saver(code);
                updates.check_wait(code == NoticeCode::ScreenSaverCleared);
            }
        }
        assert!(updates.pending(), "missing {code:?}");
        updates.send(tx.try_reserve().unwrap());
        assert!(
            matches!(rx.try_recv(), Ok(PluginControlMessage::Notice { code: sent, .. }) if sent == code)
        );
    }
    assert!(!updates.pending());
}

#[tokio::test]
async fn late_cleanup_cannot_release_the_next_viewers_shift() {
    let mut q = ViewerQueues::new().await;
    let _commands = attach(&mut q.manager, "next", &q.displays);
    for key in ["v", "next"] {
        let mut st = q.manager.running[key].input_state.lock().unwrap();
        st.shown_id = st.active_display_id();
    }
    let (tx, rx) = mpsc::channel(8);
    q.manager.running.get_mut("next").unwrap().input_tx = tx;
    q.manager.start_input_thread(
        rx,
        &q.manager.running["next"].input_state,
        false,
        &CursorSender::new(q.tx.clone(), false),
        &q.tx,
    );
    q.start_inputs();
    let shift = |action| HostControlMessage::Input {
        event: RemoteDesktopInputEvent::Key {
            code: "ShiftLeft".into(),
            action,
            modifiers: vec![],
        },
    };
    q.send(shift(rd_protocol::KeyAction::Down)).await;
    let (entered, wait) = oneshot::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    q.manager.running["v"]
        .input_tx
        .send(InputTaskCommand::Barrier(entered, blocked))
        .await
        .unwrap();
    wait.await.unwrap();
    assert!(q.desk.shift_held.load(Ordering::SeqCst));
    q.send(click(MouseButtonAction::Click)).await;
    q.send(mode(SessionMode::View)).await;
    q.manager
        .dispatch_control_message("next", 2, mode(SessionMode::Control))
        .await;
    q.manager
        .dispatch_control_message("next", 2, shift(rd_protocol::KeyAction::Down))
        .await;
    q.drain_viewer("next").await;
    let released_before_handoff = q.desk.releases.load(Ordering::SeqCst);
    resume.send(()).unwrap();
    q.send(HostControlMessage::InputReleaseAll).await;
    q.drain_inputs().await;
    assert!(
        q.desk.shift_held.load(Ordering::SeqCst),
        "late release cleared the new owner's Shift"
    );
    assert_eq!(released_before_handoff, 1);
    assert_eq!(q.desk.inputs.lock().unwrap().len(), 2);
    q.manager
        .dispatch_control_message("next", 2, shift(rd_protocol::KeyAction::Up))
        .await;
    q.drain_viewer("next").await;
    assert!(!q.desk.shift_held.load(Ordering::SeqCst));
}

async fn drain_worker(viewer: &RunningViewer) {
    let tx = &viewer.input_tx;
    // Taking the last item means every earlier item has been processed.
    tx.send(InputTaskCommand::CheckState).await.unwrap();
    drop(
        tokio::time::timeout(Duration::from_secs(5), tx.reserve_many(tx.max_capacity()))
            .await
            .unwrap()
            .unwrap(),
    );
}

async fn open_viewer(manager: &mut SessionManager, key: &str, control: u32, credit: u32) {
    for (stream_id, channel, window) in [
        (control, "rd/control", credit),
        (control + 2, "rd/video", VIDEO_RECV_WINDOW),
    ] {
        manager
            .handle_open(
                stream_id,
                OpenPayload {
                    channel: channel.into(),
                    init_window: Some(window),
                    meta: Some(std::collections::BTreeMap::from([(
                        "viewerId".into(),
                        key.into(),
                    )])),
                    host_id: None,
                    plugin_id: None,
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                },
            )
            .await;
    }
    manager
        .dispatch_control_message(
            key,
            control,
            HostControlMessage::SessionStart {
                viewer_id: key.into(),
                mode: SessionMode::Control,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::Jpeg,
                display_index: 0,
                map_primary_modifier: false,
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
            },
        )
        .await;
}

#[tokio::test]
async fn control_timeout_ends_both_streams_only_for_the_stalled_viewer() {
    use rd_ipc::BusFrameType;
    use tokio::io::AsyncReadExt;
    let desk = Desk::new(Duration::ZERO);
    let (io, mut peer) = tokio::io::duplex(1 << 20);
    let client = StreamBusClient::from_async_stream(io);
    let mut manager = SessionManager::new(desk, client.handle.clone());
    open_viewer(&mut manager, "stalled", 2, 1).await;
    open_viewer(&mut manager, "other", 6, CONTROL_RECV_WINDOW).await;
    let mut decoder = rd_ipc::BusFrameDecoder::new();
    let mut buf = [0; 8192];
    let mut ended = Vec::new();
    let mut saw_other = false;
    let mut saw_picture = false;
    let mut resumed = false;
    let result = tokio::time::timeout(CONTROL_SEND_TIMEOUT + Duration::from_secs(4), async {
        loop {
            let n = tokio::select! {
                finished = manager.next_finished() => {
                    manager.finish_viewer(finished).await;
                    continue;
                }
                read = peer.read(&mut buf) => read.unwrap(),
            };
            assert_ne!(n, 0);
            for f in decoder.push(&buf[..n]).unwrap() {
                match (f.frame_type, f.stream_id) {
                    (BusFrameType::End | BusFrameType::Cancel, id) => ended.push(id),
                    (BusFrameType::Data, 4) => saw_picture = true,
                    (BusFrameType::Data, 8) if resumed => return,
                    (BusFrameType::Data, 8) => saw_other = true,
                    _ => {}
                }
            }
            if ended.len() == 2 && !resumed {
                assert!(saw_picture && saw_other);
                manager
                    .dispatch_control_message("other", 6, HostControlMessage::VideoRequestKeyframe)
                    .await;
                resumed = true;
            }
        }
    })
    .await;
    ended.sort_unstable();
    assert_eq!(ended, [2, 4], "missing terminal frames");
    result.expect("second viewer stopped");
    assert!(!manager.running.contains_key("stalled"));
    assert!(manager.running.contains_key("other"));
    for id in [2, 4] {
        assert!(!manager.stream_roles.contains_key(&id));
        assert!(manager.bus.available_send_credit(id).is_none());
    }
}

#[tokio::test]
async fn a_stalled_writer_replays_the_static_target_after_the_notice() {
    use rd_ipc::{encode_bus_frame, encode_credit_payload, BusFrame, BusFrameType};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let desk = Desk::new(Duration::ZERO);
    let (io, mut peer) = tokio::io::duplex(1 << 20);
    let client = StreamBusClient::from_async_stream(io);
    let mut manager = SessionManager::new(desk.clone(), client.handle.clone());
    open_viewer(&mut manager, "v", 2, 0).await;
    manager.dispatch_control_message("v", 2, select(1)).await;
    let mut bus = rd_ipc::BusFrameDecoder::new();
    let mut video = rd_protocol::VideoPacketDecoder::new();
    let mut control = ControlMessageDecoder::new();
    let mut buf = [0; 8192];
    let mut announced = false;
    let mut early = None;
    tokio::time::timeout(CONTROL_SEND_TIMEOUT, async {
        loop {
            let n = peer.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            for frame in bus.push(&buf[..n]).unwrap() {
                if frame.frame_type != BusFrameType::Data {
                    continue;
                }
                if frame.stream_id == 2 {
                    announced |= control
                        .push::<PluginControlMessage>(&frame.payload)
                        .unwrap()
                        .iter()
                        .any(|m| {
                            matches!(
                                m,
                                PluginControlMessage::DisplaysChanged {
                                    active_display_index: 1,
                                    ..
                                }
                            )
                        });
                    continue;
                }
                for packet in video.push(&frame.payload).unwrap() {
                    let h = packet.header;
                    assert_eq!((h.frame_kind, h.display_index), (FrameKind::JpegFrame, 1));
                    if announced {
                        assert_eq!(early, Some(h.timestamp_us));
                        return;
                    }
                    assert!(early.replace(h.timestamp_us).is_none());
                    manager
                        .dispatch_control_message(
                            "v",
                            2,
                            HostControlMessage::VideoAck {
                                seq: h.seq,
                                decode_ms: None,
                                recv_at_us: None,
                                bytes: None,
                            },
                        )
                        .await;
                    manager
                        .dispatch_control_message("v", 2, click(MouseButtonAction::Click))
                        .await;
                    drain_worker(&manager.running["v"]).await;
                    assert!(desk.inputs.lock().unwrap().is_empty());
                    let credit = BusFrame {
                        frame_type: BusFrameType::Credit,
                        stream_id: 2,
                        payload: bytes::Bytes::copy_from_slice(&encode_credit_payload(
                            CONTROL_RECV_WINDOW,
                        )),
                    };
                    peer.write_all(&encode_bus_frame(&credit).unwrap())
                        .await
                        .unwrap();
                }
            }
        }
    })
    .await
    .expect("no static replay after control credit returned");
    manager
        .dispatch_control_message("v", 2, click(MouseButtonAction::Click))
        .await;
    drain_worker(&manager.running["v"]).await;
    assert_eq!(desk.inputs.lock().unwrap()[0].0, desk.list_displays()[1].id);
}

#[tokio::test]
async fn sleep_cancels_a_click_already_in_the_input_queue() {
    let mut q = ViewerQueues::new().await;
    q.watching_first();
    let state = q.manager.running["v"].input_state.clone();
    let interrupted = Arc::new(tokio::sync::Semaphore::new(0));
    q.desk.capture_status.store(256, Ordering::SeqCst);
    state.lock().unwrap().capture = Some((256, interrupted.clone()));
    q.send(click(MouseButtonAction::Click)).await;
    interrupted.close();
    q.desk.capture_status.store(516, Ordering::SeqCst);
    q.start_inputs();
    q.drain_inputs().await;
    assert!(q.desk.inputs.lock().unwrap().is_empty());
    q.desk.capture_status.store(768, Ordering::SeqCst);
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert!(q.desk.inputs.lock().unwrap().is_empty());
    state.lock().unwrap().capture = Some((768, Arc::new(tokio::sync::Semaphore::new(0))));
    q.send(click(MouseButtonAction::Click)).await;
    q.drain_inputs().await;
    assert_eq!(q.desk.inputs.lock().unwrap().len(), 1);
}
