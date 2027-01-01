//! Rate control tests with a synthetic capture source and an observable encoder queue.
use super::*;
use crate::display_switch_tests::Desk;
use rd_ipc::StreamBusClient;

fn pipeline() -> (
    ViewerPipeline,
    mpsc::Receiver<EncoderWorkerCmd>,
    mpsc::Receiver<PluginControlMessage>,
) {
    pipeline_with_backend(crate::platform::create_backend(true))
}

fn pipeline_with_backend(
    backend: Arc<dyn PlatformBackend>,
) -> (
    ViewerPipeline,
    mpsc::Receiver<EncoderWorkerCmd>,
    mpsc::Receiver<PluginControlMessage>,
) {
    let displays = backend.list_displays();
    let (client, _peer) = tokio::io::duplex(1024);
    let (tx, commands) = mpsc::channel(8);
    let (ctrl_out_tx, controls) = mpsc::channel(8);
    let target = CaptureTarget {
        display_id: displays[0].id,
        width: 32,
        height: 32,
        fps: 60,
        local_cursor: true,
        cursor_images: false,
    };
    let pipeline = ViewerPipeline {
        capture: Default::default(),
        display_stage: DisplayStage::AwaitingPicture,
        bus: StreamBusClient::from_async_stream(client).handle,
        video_stream_id: 4,
        ctrl_out_tx,
        codec: VideoCodec::H264,
        hardware_used: false,
        local_cursor: true,
        cursor_images: false,
        displays,
        active_display_index: 0,
        target_w: target.width,
        target_h: target.height,
        abr: AbrController::new(QualityPreset::Auto),
        dirty: FrameDirtyDetector::new(),
        encoder_worker: EncoderWorkerHandle {
            tx,
            in_flight: Arc::new(AtomicU32::new(0)),
        },
        last_sent_avcc: None,
        next_encoder_fps: None,
        pending_frame: None,
        last_frame: None,
        feed: CaptureFeed::new(backend, target),
        shown_since: Instant::now(),
        last_submission: None,
        next_due: Instant::now(),
        tail_timer_deadline: None,
        static_refine_deadline: None,
        refined_since_last_motion: false,
        telemetry: TelemetryTracker::default(),
    };
    (pipeline, commands, controls)
}

async fn congested_pipeline() -> (ViewerPipeline, Arc<Desk>) {
    let desk = Desk::new(Duration::ZERO);
    let (mut p, _, _) = pipeline_with_backend(desk.clone());
    assert!(matches!(p.feed.next().await, FeedEvent::Frame(_)));
    let start = Instant::now();
    for step in 1..=30 {
        p.abr
            .on_post_encode_drop(start + Duration::from_millis(500 * step));
        if p.abr.target_fps() <= 30 {
            break;
        }
    }
    assert_eq!(p.abr.target_fps(), 30);
    (p, desk)
}

async fn check_capture_restore(first_fps: u32) {
    let (mut p, desk) = congested_pipeline().await;
    p.local_cursor = false;
    p.apply_capture_target(p.active_display().id);
    assert_eq!(*desk.capture_updates.lock().unwrap(), [30]);

    p.set_video_rate(Some((1_000_000, first_fps)));
    assert_eq!(*desk.capture_updates.lock().unwrap(), [30, 60]);
    for fps in [24, 0, 15, 60] {
        p.set_video_rate(Some((1_000_000, fps)));
    }
    p.set_video_rate(None);
    assert_eq!(*desk.capture_updates.lock().unwrap(), [30, 60]);
}

#[tokio::test]
async fn app_takeover_restores_reduced_capture_once() {
    check_capture_restore(60).await;
}

#[tokio::test]
async fn app_takeover_restores_reduced_capture_even_at_zero_fps() {
    check_capture_restore(0).await;
}

#[tokio::test]
async fn app_takeover_leaves_capture_at_preset_fps_after_congestion() {
    let (mut p, desk) = congested_pipeline().await;
    // Only the encoder slowed down. Capture is still at 60 fps.
    p.set_video_rate(Some((1_000_000, 60)));
    assert!(desk.capture_updates.lock().unwrap().is_empty());
}

fn picture(timestamp_us: u64) -> Arc<CapturedFrame> {
    CapturedFrame::from_bgra(
        1,
        vec![0; 4096],
        32,
        32,
        128,
        timestamp_us,
        false,
        Some(true),
    )
}

#[tokio::test]
async fn app_limits_survive_preset_display_and_pause_changes() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((9_000_000, 48)));
    p.abr.set_preset(QualityPreset::Smooth);
    assert_eq!(
        (p.abr.target_bitrate_bps(), p.abr.target_fps()),
        (2_500_000, 30)
    );
    p.abr.set_preset(QualityPreset::Auto);
    p.abr.set_paused(true);
    p.active_display_index = 1;
    p.apply_capture_target(p.active_display().id);
    p.abr.set_paused(false);
    assert_eq!(
        (p.abr.target_bitrate_bps(), p.abr.target_fps()),
        (9_000_000, 48)
    );
    p.set_video_rate(Some((1, 0)));
    p.on_captured_frame(picture(1), true);
    p.on_captured_frame(picture(2), false);
    p.trigger_static_refinement();
    assert!(queue.try_recv().is_err());
    p.set_video_rate(Some((0, 5)));
    assert_eq!(p.abr.frame_interval(), Duration::from_millis(200));
    let EncoderWorkerCmd::Encode {
        frame,
        bitrate_bps,
        fps,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!((frame.timestamp_us, bitrate_bps), (2, 200_000));
    assert_eq!(fps, Some(5));
    p.abr.set_paused(true);
    p.set_video_rate(Some((1_000_000, 30)));
    assert!(p.abr.is_paused());
}

#[test]
fn app_rate_uses_only_decode_feedback_and_needs_no_acks() {
    let mut abr = AbrController::new(QualityPreset::Auto);
    let t = Instant::now();
    abr.on_media_frame_sent(1, 100_000, true, true, t);
    abr.set_video_rate(Some((3_000_000, 30)), t);
    for seq in 2..102 {
        let now = t + Duration::from_millis(40 * seq as u64);
        assert!(matches!(
            abr.on_dirty_frame(now),
            FrameDecision::Encode { .. }
        ));
        abr.on_media_frame_sent(seq, 12_000, false, false, now);
        assert_eq!((abr.in_flight_count(), abr.in_flight_bytes()), (0, 0));
    }
    for i in 0..70 {
        abr.on_ack_sample(
            AckSample {
                seq: 1,
                decode_ms: Some(if i < 6 { 60.0 } else { 1.0 }),
                recv_at_us: Some(1),
                bytes: Some(1),
            },
            t + Duration::from_millis(5000 + 150 * i),
        );
        if i == 5 {
            assert_eq!(abr.recommended_max_height(), Some(1080));
        }
    }
    assert_eq!(abr.recommended_max_height(), None);
    assert_eq!(abr.min_rtt_ms(), 0.0);
    assert_eq!(abr.target_bitrate_bps(), 3_000_000);
    assert_eq!(abr.stats().sent_frames, 101);
}

#[test]
fn fake_clock_steps_down_and_back_without_bursts_or_extra_keyframes() {
    let mut abr = AbrController::new(QualityPreset::Auto);
    let t = Instant::now();
    let mut seq = 0;
    for (second, bps) in [8_000_000u32, 1_000_000, 1_000_000, 8_000_000, 8_000_000]
        .into_iter()
        .enumerate()
    {
        let start = t + Duration::from_secs(second as u64);
        let bytes = bps / 8;
        let frame = bytes / 25;
        let mut sent = 0;
        for ms in 0..1000 {
            let now = start + Duration::from_millis(ms);
            if ms % 50 == 0 {
                abr.set_video_rate(Some((bps, 60)), now);
            }
            if let FrameDecision::Encode { force_keyframe, .. } = abr.on_dirty_frame(now) {
                assert_eq!(force_keyframe, seq == 0);
                seq += 1;
                abr.on_media_frame_sent(seq, frame, force_keyframe, force_keyframe, now);
                sent += frame;
                assert!(sent <= bytes * (ms as u32 + 60) / 1000 + frame);
            }
        }
        if second != 1 {
            assert!(
                sent.abs_diff(bytes) < bytes / 10,
                "second {second}: {sent} bytes"
            );
        }
    }
    assert_eq!(abr.stats().dropped_frames, 0);
}

#[tokio::test]
async fn large_frame_holds_only_the_newest_picture_until_the_debt_drains() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((1_000_000, 30)));
    let t = Instant::now();
    p.abr.on_media_frame_sent(1, 50_000, true, true, t);
    p.on_captured_frame(picture(1), false);
    p.on_captured_frame(picture(2), false);
    assert!(queue.try_recv().is_err());
    let due = p.tail_timer_deadline.unwrap();
    assert_eq!(due, t + Duration::from_millis(340));
    assert!(matches!(
        p.abr.on_dirty_frame(due - Duration::from_micros(1)),
        FrameDecision::Drop
    ));
    p.flush_pending_frame_at(due);
    let EncoderWorkerCmd::Encode { frame, options, .. } = queue.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(frame.timestamp_us, 2);
    assert!(!options.force_keyframe);
    assert_eq!(p.abr.stats().dropped_frames, 0);
    assert!(p.tail_timer_deadline.is_none());
}

#[test]
fn changing_rate_drains_elapsed_time_at_the_previous_rate() {
    let mut abr = AbrController::new(QualityPreset::Auto);
    let t = Instant::now();
    abr.set_video_rate(Some((8_000_000, 30)), t);
    abr.on_media_frame_sent(1, 100_000, true, true, t);
    abr.set_video_rate(Some((1_000_000, 30)), t + Duration::from_millis(80));
    assert!(matches!(
        abr.on_dirty_frame(t + Duration::from_millis(179)),
        FrameDecision::Drop
    ));
    assert!(matches!(
        abr.on_dirty_frame(t + Duration::from_millis(180)),
        FrameDecision::Encode { .. }
    ));
}

#[tokio::test]
async fn app_pacing_waits_for_the_previous_encoded_size_and_respects_new_fps() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((1_000_000, 30)));
    p.on_captured_frame(picture(1), false);
    assert!(queue.try_recv().is_ok());
    let next = p.next_due;
    p.set_video_rate(Some((1_000_000, 10)));
    assert!(p.next_due >= next + Duration::from_millis(66));
    p.on_captured_frame(picture(2), false);
    p.flush_pending_frame_at(p.next_due);
    assert!(queue.try_recv().is_err());
    p.encoder_worker.mark_output_received();
    p.flush_pending_frame_at(p.next_due);
    assert!(queue.try_recv().is_ok());
}

#[tokio::test]
async fn static_quality_change_replays_only_an_unchanged_capture_target() {
    let desk = Desk::new(Duration::ZERO);
    desk.capture_status.store(256, Ordering::SeqCst);
    let (mut p, mut queue, _) = pipeline_with_backend(desk);
    let id = p.displays[0].id;
    (p.displays[0].width, p.displays[0].height) = (2560, 1600);
    (p.target_w, p.target_h) = (2304, 1440);
    p.apply_capture_target(id);
    assert!(matches!(p.feed.next().await, FeedEvent::Paused(_)));
    let FeedEvent::Frame(still) = p.feed.next().await else {
        panic!("expected an initial picture")
    };
    p.last_frame = Some(still.clone());
    p.abr.on_media_frame_sent(1, 1024, true, true, Instant::now());

    // Auto and Crisp both capture at 1440p60. Only the encoder needs a new picture.
    p.set_quality(QualityPreset::Crisp).await;
    let EncoderWorkerCmd::Encode {
        frame,
        options,
        meta,
        bitrate_bps,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!("expected the static picture at Crisp quality")
    };
    assert!(Arc::ptr_eq(&frame, &still));
    assert!(options.force_keyframe && meta.emit_config);
    assert_eq!(bitrate_bps, 8_000_000);
    assert_eq!((meta.width, meta.height), (2304, 1440));
    p.encoder_worker.mark_output_received();
    p.abr.on_media_frame_sent(2, 1024, true, true, Instant::now());
    p.static_refine_deadline = Some(Instant::now());

    // Native keeps 60 fps but needs a fresh 1600p capture.
    let configure = async {
        let command = tokio::time::timeout(Duration::from_secs(1), queue.recv()).await;
        let Ok(Some(EncoderWorkerCmd::Configure {
            width,
            height,
            reply: Some(reply),
            ..
        })) = command
        else {
            panic!("expected a resize")
        };
        assert_eq!((width, height), (2560, 1600));
        reply.send((VideoCodec::H264, true)).unwrap();
    };
    tokio::join!(p.set_quality(QualityPreset::Native), configure);
    assert!(p.static_refine_deadline.is_none());
    assert!(queue.try_recv().is_err());

    let fresh = CapturedFrame::from_bgra(
        id,
        vec![0; 2560 * 1600 * 4],
        2560,
        1600,
        2560 * 4,
        still.timestamp_us + 1,
        false,
        Some(false),
    );
    p.on_captured_frame(fresh.clone(), false);
    p.flush_pending_frame_at(p.next_due);
    let EncoderWorkerCmd::Encode {
        frame,
        options,
        meta,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!("expected the native picture")
    };
    assert!(Arc::ptr_eq(&frame, &fresh));
    assert!(options.force_keyframe && meta.emit_config);
    assert_eq!((meta.width, meta.height), (2560, 1600));
    assert!(queue.try_recv().is_err());
}

#[tokio::test]
async fn keyframe_request_bypasses_debt_and_replays_the_latest_picture() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((1_000_000, 30)));
    p.abr
        .on_media_frame_sent(1, 100_000, true, true, Instant::now());
    p.last_frame = Some(picture(1));
    p.on_captured_frame(picture(2), false);
    assert!(queue.try_recv().is_err());
    p.request_keyframe();
    let EncoderWorkerCmd::Encode {
        frame,
        options,
        meta,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!(frame.timestamp_us, 2);
    assert!(options.force_keyframe && meta.emit_config);
    assert!(p.pending_frame.is_none());
    p.set_video_rate(Some((1_000_000, 0)));
    p.request_keyframe();
    assert!(queue.try_recv().is_err());
}

#[test]
fn credit_timeout_recovers_with_idr_without_lowering_the_rate() {
    let mut abr = AbrController::new(QualityPreset::Auto);
    let t = Instant::now();
    let saved = abr.target_bitrate_bps();
    abr.set_video_rate(Some((6_000_000, 50)), t);
    abr.on_media_frame_sent(1, 200, true, true, t);
    let now = t + Duration::from_secs(1);
    abr.on_post_encode_drop(now);
    assert!(matches!(
        abr.on_dirty_frame(now),
        FrameDecision::Encode {
            force_keyframe: true,
            idr_reason: Some(IdrReason::PostEncodeDrop),
            bitrate_bps: 6_000_000,
            ..
        }
    ));
    assert_eq!(abr.stats().dropped_frames, 1);
    abr.set_video_rate(None, now);
    assert_eq!(abr.target_bitrate_bps(), saved);
}

#[tokio::test]
async fn static_refinement_is_sent_once_without_a_bitrate_boost() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((1_000_000, 30)));
    p.last_frame = Some(picture(1));
    p.abr
        .on_media_frame_sent(1, 100_000, true, true, Instant::now());
    p.trigger_static_refinement();
    assert!(queue.try_recv().is_err());
    let due = p.static_refine_deadline.unwrap();
    p.trigger_static_refinement_at(due);
    let EncoderWorkerCmd::Encode {
        meta,
        options,
        bitrate_bps,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!()
    };
    assert!(meta.is_refinement);
    assert!(!options.force_keyframe && !options.quality_refine);
    assert_eq!(bitrate_bps, 1_000_000);
    p.trigger_static_refinement();
    assert!(queue.try_recv().is_err());
}

#[tokio::test]
async fn stats_use_the_effective_rate_and_no_network_history() {
    let (mut p, _, mut controls) = pipeline();
    let t = Instant::now();
    p.abr.on_media_frame_sent(1, 1400, true, true, t);
    p.abr.on_ack(1, Some(8.0), t + Duration::from_millis(120));
    p.abr.on_media_frame_sent(2, 1500, false, false, t);
    p.set_video_rate(Some((50_000_000, 100)));
    p.emit_stats();
    let PluginControlMessage::SessionStats {
        bitrate_bps,
        estimated_bandwidth_bps,
        rtt_ms,
        min_rtt_ms,
        queue_delay_ms,
        in_flight_frames,
        in_flight_bytes,
        decode_ms,
        ..
    } = controls.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!(
        (bitrate_bps, estimated_bandwidth_bps),
        (12_000_000, 12_000_000)
    );
    assert_eq!((rtt_ms, min_rtt_ms, queue_delay_ms), (0.0, 0.0, 0.0));
    assert_eq!((in_flight_frames, in_flight_bytes), (0, 0));
    assert_eq!(decode_ms, 8.0);
    assert_eq!(p.abr.stats().target_fps, 60);
}

#[test]
fn handback_preserves_the_learned_rate_but_forgets_old_network_samples() {
    let mut abr = AbrController::new(QualityPreset::Auto);
    let t = Instant::now() + Duration::from_secs(1);
    abr.on_media_frame_sent(1, 1000, true, true, t);
    abr.on_ack(1, None, t + Duration::from_millis(30));
    abr.on_post_encode_drop(t + Duration::from_secs(1));
    let saved = (abr.target_bitrate_bps(), abr.estimated_bandwidth_bps());
    assert!(saved.0 < 5_000_000);
    abr.on_media_frame_sent(2, 500, true, true, t);
    let now = t + Duration::from_secs(2);
    abr.set_video_rate(Some((9_000_000, 30)), now);
    abr.set_preset(QualityPreset::Crisp);
    abr.set_video_rate(Some((500_000, 15)), now);
    abr.on_media_frame_sent(3, 700, false, false, now);
    abr.set_video_rate(None, now);
    assert_eq!(
        (abr.target_bitrate_bps(), abr.estimated_bandwidth_bps()),
        saved
    );
    assert_eq!(
        (
            abr.in_flight_count(),
            abr.min_rtt_ms(),
            abr.stats().ewma_rtt_ms
        ),
        (0, 0.0, 0.0)
    );
    abr.on_media_frame_sent(4, 900, false, false, now);
    abr.on_ack(4, None, now + Duration::from_millis(100));
    assert_eq!(abr.min_rtt_ms(), 100.0);
    assert_eq!(abr.in_flight_count(), 0);
}

#[test]
fn handback_before_any_autonomous_send_starts_conservatively() {
    for (last, expected) in [(500_000, 500_000), (9_000_000, 5_000_000)] {
        let mut abr = AbrController::new(QualityPreset::Auto);
        let t = Instant::now();
        abr.set_video_rate(Some((last, 30)), t);
        abr.on_media_frame_sent(1, 10_000, true, true, t);
        abr.set_video_rate(None, t);
        assert_eq!(abr.target_bitrate_bps(), expected);
        assert_eq!(
            abr.estimated_bandwidth_bps(),
            (expected as f64 / rd_abr::controller::TARGET_BWE_UTILIZATION).round() as u32
        );
    }
}

#[tokio::test]
async fn jitter_and_late_timers_keep_the_sixty_fps_grid() {
    let (mut p, mut queue, _) = pipeline();
    p.set_video_rate(Some((8_000_000, 60)));
    let origin = Instant::now() + Duration::from_millis(3);
    p.next_due = origin;
    let mut seed = 12345_u32;
    let mut jitter = |range| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        u64::from(seed) % range
    };
    let mut sent = 0;
    let mut delay = Duration::ZERO;
    let captures: Vec<_> = (0..=600)
        .map(|i| {
            let offset = Duration::from_micros(i * 1_000_000 / 60 + jitter(4001));
            origin + offset - Duration::from_millis(2)
        })
        .collect();
    for (i, pair) in captures.windows(2).enumerate() {
        let i = i as u64;
        let captured = pair[0];
        // A pending picture is overwritten if the next capture beats its timer.
        p.pending_frame = Some(picture(i));
        p.flush_pending_frame_at(captured);
        let mut submitted = captured;
        if let Some(deadline) = p.tail_timer_deadline {
            submitted = deadline + Duration::from_micros(jitter(1001));
            if submitted >= pair[1] {
                continue;
            }
            p.flush_pending_frame_at(submitted);
        }
        let EncoderWorkerCmd::Encode { frame, .. } = queue.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(frame.timestamp_us, i);
        sent += 1;
        delay += submitted - captured;
        p.encoder_worker.mark_output_received();
        p.abr
            .on_media_frame_sent(sent, 1000, sent == 1, sent == 1, submitted);
    }
    eprintln!("sent {sent} of 600, mean delay {:?}", delay / sent.max(1));
    assert!(
        sent >= 599,
        "sent {sent} of 600, mean delay {:?}",
        delay / sent.max(1)
    );
    assert!(
        delay / sent < Duration::from_millis(2),
        "mean delay {:?}",
        delay / sent
    );

    let wake = origin + Duration::from_secs(20);
    p.pending_frame = Some(picture(601));
    p.flush_pending_frame_at(wake);
    assert_eq!(p.next_due, wake + p.abr.frame_interval());
}

#[tokio::test]
async fn sixty_captures_per_second_supply_the_latest_picture_at_30_and_24_fps() {
    for fps in [30, 24] {
        let (mut p, mut queue, _) = pipeline();
        p.set_video_rate(Some((8_000_000, fps)));
        // Keep captures ahead of the real clock and 1 ms off the timer grid.
        let start = Instant::now() + Duration::from_secs(1);
        let capture_at = |i| start + Duration::from_micros(i * 1_000_000 / 60);
        let first = start + Duration::from_millis(1);
        let interval = Duration::from_micros(1_000_000 / u64::from(fps));
        p.next_due = first;
        let mut sent = 0;
        for i in 0..60 {
            p.on_captured_frame(picture(i), false);
            let due = p.tail_timer_deadline.unwrap();
            assert!(due >= capture_at(i));
            if due >= capture_at(i + 1) {
                assert!(queue.try_recv().is_err());
                continue;
            }
            p.flush_pending_frame_at(due);
            let EncoderWorkerCmd::Encode {
                frame,
                meta,
                fps: update,
                ..
            } = queue.try_recv().unwrap()
            else {
                panic!()
            };
            assert_eq!(frame.timestamp_us, i);
            assert_eq!(meta.encode_started_at, first + interval * sent);
            assert_eq!(update, (sent == 0).then_some(fps));
            sent += 1;
            p.encoder_worker.mark_output_received();
            p.abr
                .on_media_frame_sent(sent, 1000, sent == 1, sent == 1, due);
        }
        assert_eq!(sent, fps);
    }
}

#[tokio::test]
async fn a_slow_initial_keyframe_keeps_only_the_latest_tail_picture() {
    let (mut p, mut queue, _) = pipeline();
    p.on_captured_frame(picture(1), false);
    let EncoderWorkerCmd::Encode { options, .. } = queue.try_recv().unwrap() else {
        panic!("missing first frame");
    };
    assert!(options.force_keyframe);

    // The first encode is still outstanding when two more deadlines pass.
    let due = p.next_due;
    for n in 2..=3 {
        p.pending_frame = Some(picture(n));
        p.flush_pending_frame_at(due + p.abr.frame_interval() * (n as u32 - 2));
        assert!(queue.try_recv().is_err(), "requested a second initial IDR");
    }

    p.request_keyframe();
    assert!(queue.try_recv().is_err(), "duplicated the initial IDR");
    p.encoder_worker.mark_output_received();
    let sent = due + p.abr.frame_interval() * 2;
    p.abr.on_media_frame_sent(1, 1024, true, true, sent);
    p.flush_pending_frame_at(sent);
    let EncoderWorkerCmd::Encode { frame, options, .. } = queue.try_recv().unwrap() else {
        panic!("missing tail frame");
    };
    assert_eq!(frame.timestamp_us, 3);
    assert!(!options.force_keyframe);
}

#[tokio::test]
async fn automatic_pause_keeps_the_newest_capture_for_resume() {
    let (mut p, mut queue, _) = pipeline();
    p.on_captured_frame(picture(1), false);
    queue.try_recv().unwrap();
    p.on_captured_frame(picture(2), true);
    p.abr.set_paused(true);
    p.pause_encoding();
    p.encoder_worker.mark_output_received();
    p.abr.set_paused(false);
    p.replay_latest();
    let EncoderWorkerCmd::Encode { frame, options, .. } = queue.try_recv().unwrap() else {
        panic!("missing resume frame");
    };
    assert!(options.force_keyframe);
    assert_eq!(frame.timestamp_us, 2);
}

#[tokio::test]
async fn empty_initial_callback_retries_the_latest_capture() {
    for newer in [false, true] {
        let (mut p, mut queue, _) = pipeline();
        let state = Mutex::new(InputRoutingState::new(
            SessionMode::Control,
            p.displays.clone(),
            0,
            false,
        ));
        p.on_captured_frame(picture(1), false);
        let EncoderWorkerCmd::Encode { meta, .. } = queue.try_recv().unwrap() else {
            panic!("missing first frame");
        };
        if newer {
            p.on_captured_frame(picture(2), true);
            p.request_keyframe();
        }
        let out = AsyncEncodedOutput {
            frame: None,
            meta,
            encoded_at: Instant::now(),
        };
        assert!(p.handle_encoded_output(out, &state).await);
        assert!(state.lock().unwrap().route().is_none());
        p.flush_pending_frame_at(Instant::now() + Duration::from_secs(1));
        let EncoderWorkerCmd::Encode { frame, options, .. } = queue.try_recv().unwrap() else {
            panic!("missing retry");
        };
        assert!(options.force_keyframe);
        assert_eq!(frame.timestamp_us, if newer { 2 } else { 1 });
    }
}

#[tokio::test]
async fn a_static_first_sample_can_start_video_even_without_dirty_rects() {
    let (mut p, mut queue, _) = pipeline();
    let mut frame = picture(1);
    Arc::get_mut(&mut frame).unwrap().dirty_hint = Some(false);
    p.on_captured_frame(frame, false);
    let EncoderWorkerCmd::Encode { options, meta, .. } = queue.try_recv().unwrap() else {
        panic!("missing first frame");
    };
    assert!(options.force_keyframe && meta.emit_config);
}

#[tokio::test]
async fn capture_pause_retires_encoding_replay_and_credit_on_the_same_display() {
    let (mut p, mut queue, _) = pipeline();
    p.on_captured_frame(picture(1), false);
    let EncoderWorkerCmd::Encode { meta, .. } = queue.try_recv().unwrap() else {
        panic!("expected an encode");
    };
    let seq = p.abr.alloc_seq();
    let now = Instant::now();
    p.abr.on_media_frame_sent(seq, 1000, true, true, now);
    p.pending_frame = Some(picture(2));
    p.last_sent_avcc = Some(vec![1, 2]);
    p.tail_timer_deadline = Some(now);
    p.static_refine_deadline = Some(now);
    p.display_stage = DisplayStage::Streaming;
    p.invalidate_picture();
    assert!(p.pending_frame.is_none() && p.last_frame.is_none());
    assert!(p.last_sent_avcc.is_none() && p.static_refine_deadline.is_none());
    assert!(p.tail_timer_deadline.is_none());
    assert_eq!(p.abr.in_flight_count(), 0);
    assert!(p.abr.alloc_seq() > seq);
    p.request_keyframe();
    p.trigger_static_refinement_at(now + Duration::from_secs(5));
    let input = Mutex::new(InputRoutingState::new(
        SessionMode::Control,
        p.displays.clone(),
        0,
        false,
    ));
    let late = AsyncEncodedOutput {
        meta,
        encoded_at: Instant::now(),
        frame: Some(EncodedFrame {
            avcc_config: Some(vec![1, 2]),
            payload: vec![3],
            is_keyframe: true,
            hardware_encoded: true,
        }),
    };
    assert!(p.handle_encoded_output(late, &input).await);
    assert!(queue.try_recv().is_err());
    assert!(input.lock().unwrap().route().is_none());
    p.on_captured_frame(picture(3), false);
    let EncoderWorkerCmd::Encode {
        frame,
        options,
        meta,
        ..
    } = queue.try_recv().unwrap()
    else {
        panic!("expected a new encode");
    };
    assert!(options.force_keyframe && meta.emit_config);
    assert_eq!(frame.timestamp_us, 3);
}
