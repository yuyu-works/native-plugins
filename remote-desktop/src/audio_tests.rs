use super::*;
use std::f32::consts::TAU;

fn tone() -> Vec<f32> {
    (0..FRAME)
        .flat_map(|i| [(i as f32 * TAU / 48.).sin() * 0.5; 2])
        .collect()
}

// Keep exactly the production PCM assembly and silence test, without a device.
pub(crate) fn test_feeder(signal: Arc<Signal>) -> impl FnMut(&[f32], u64) {
    let (tx, mut rx) = mpsc::channel(4);
    let mut input = Input::new(tx).unwrap();
    input.signal = signal;
    move |pcm, first| {
        input.feed(pcm, first).unwrap();
        while rx.try_recv().is_ok() {}
    }
}

#[test]
fn source_change_keeps_the_stream_without_a_gap() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut input = Input::new(tx).unwrap();
    let mut clean = Encoder::new().unwrap();
    let sample = tone();
    input.route("a".into(), 0);
    for n in 0..3 {
        let start = 10_000 + n * 20_000;
        input.feed(&sample[..960], start).unwrap();
        if n == 1 {
            input.route("b".into(), start + 5_000);
        }
        input.feed(&sample[960..], start + 10_000).unwrap();
        let expected = clean
            .encode(sample.as_slice().try_into().unwrap(), start)
            .unwrap()
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), expected);
        // The frame across the change started on the old device.
        let heard = [None, None, Some(50_000)][n as usize];
        assert_eq!(input.signal.latest("b").and_then(|l| l.audible), heard);
    }
}

#[test]
fn source_change_ignores_backlogged_samples_as_mute_evidence() {
    let (tx, _rx) = mpsc::channel(4);
    let mut input = Input::new(tx).unwrap();
    input.route("a".into(), 0);
    input.feed(&tone(), 0).unwrap();
    input.route("b".into(), 30_000);
    input.feed(&tone(), 20_000).unwrap();
    assert_eq!(input.signal.latest("b").unwrap().audible, None);
    input.feed(&[0.; SAMPLES], 40_000).unwrap();
    assert_eq!(input.signal.latest("b").unwrap().audible, None);
    input.feed_timed(&tone(), 60_000, None).unwrap();
    assert_eq!(input.signal.latest("b").unwrap().audible, None);
    input.feed(&tone(), 80_000).unwrap();
    assert_eq!(input.signal.latest("b").unwrap().audible, Some(80_000));
}

#[test]
fn packets_resume_after_ten_zero_frames_and_wrap() {
    let mut encoder = Encoder::new().unwrap();
    let zeros = [0.; SAMPLES];
    let data = tone();
    encoder.seq = u32::MAX;
    let packet = encoder
        .encode(data.as_slice().try_into().unwrap(), 123)
        .unwrap()
        .unwrap();
    assert_eq!(&packet[0..2], &[1, 0]);
    assert_eq!(
        u16::from_be_bytes([packet[2], packet[3]]) as usize,
        packet.len() - 16
    );
    assert_eq!(&packet[4..8], &u32::MAX.to_be_bytes());
    assert_eq!(&packet[8..16], &123u64.to_be_bytes());
    for i in 0..9 {
        let packet = encoder.encode(&zeros, 0).unwrap().unwrap();
        assert_eq!(&packet[4..8], &(i as u32).to_be_bytes());
    }
    for _ in 0..300 {
        assert!(encoder.encode(&zeros, 0).unwrap().is_none());
    }
    assert_eq!(
        encoder
            .encode(data.as_slice().try_into().unwrap(), 0)
            .unwrap()
            .unwrap()[1],
        1
    );
    assert_eq!(
        encoder
            .encode(data.as_slice().try_into().unwrap(), 0)
            .unwrap()
            .unwrap()[1],
        0
    );
}

#[test]
fn interleaved_chunks_keep_the_first_sample_clock() {
    let (tx, mut rx) = mpsc::channel(3);
    let mut input = Input::new(tx).unwrap();
    let sample = tone();
    input.feed(&sample[..480], 3000).unwrap();
    assert!(rx.try_recv().is_err());
    input.feed(&sample[480..], 8000).unwrap();
    let packet = rx.try_recv().unwrap();
    assert_eq!(&packet[8..16], &3000u64.to_be_bytes());
    drop(rx);
    assert!(!input.alive());
}

// No audio device is used. Verify a known input through the actual Opus encoder.
fn is_tone(pcm: &[f32]) -> bool {
    let mut sin = 0.;
    let mut cos = 0.;
    for (i, frame) in pcm.chunks_exact(2).enumerate() {
        let angle = i as f32 * TAU / 48.;
        sin += frame[0] * angle.sin();
        cos += frame[0] * angle.cos();
    }
    sin.hypot(cos) > FRAME as f32 * 0.005
}

fn decode_tone(packet: &[u8]) -> bool {
    let mut pcm = [0.; SAMPLES];
    let mut error = 0;
    unsafe {
        let decoder = opus::opus_decoder_create(48000, 2, &mut error);
        assert!(!decoder.is_null());
        let samples = opus::opus_decode_float(
            decoder,
            packet[16..].as_ptr(),
            (packet.len() - 16) as i32,
            pcm.as_mut_ptr(),
            FRAME as i32,
            0,
        );
        opus::opus_decoder_destroy(decoder);
        assert_eq!(samples, FRAME as i32);
    }
    is_tone(&pcm)
}

#[test]
fn opus_round_trip_has_960_stereo_frames() {
    let mut encoder = Encoder::new().unwrap();
    let packet = encoder
        .encode(tone().as_slice().try_into().unwrap(), 0)
        .unwrap()
        .unwrap();
    assert!(decode_tone(&packet));
}

#[test]
fn interruptions_discard_old_samples_and_flag_only_the_first_complete_frame() {
    for (explicit, start) in [(false, 1_010_000), (true, 20_000), (false, 100)] {
        let (tx, mut rx) = mpsc::channel(3);
        let mut input = Input::new(tx).unwrap();
        input.feed(&[0.; SAMPLES / 2], 10_000).unwrap();
        if explicit {
            input.discontinuity();
        }
        let fresh = tone();
        input.feed(&fresh, start).unwrap();
        let packet = rx.try_recv().unwrap();
        let mut clean = Encoder::new().unwrap();
        let reference = clean.encode(fresh.as_slice().try_into().unwrap(), start).unwrap().unwrap();
        assert_eq!(&packet[16..], &reference[16..]);
        assert_eq!(&packet[8..16], &start.to_be_bytes());
        assert_eq!(packet[1], 1);
        // A delayed reader can drain several consecutive packets in the same callback turn.
        input.feed(&fresh[..960], start + 20_000).unwrap();
        input.feed(&fresh[960..], start + 30_000).unwrap();
        let next = rx.try_recv().unwrap();
        assert_eq!(next[1], 0);
        assert_eq!(&next[8..16], &(start + 20_000).to_be_bytes());
        assert_eq!(input.used, 0);
    }
}

#[cfg(all(windows, debug_assertions))]
#[test]
fn wasapi_uses_the_first_sample_time_even_when_draining_a_backlog() {
    extern "C" {
        fn rd_audio_test_clock() -> i32;
    }
    assert_eq!(unsafe { rd_audio_test_clock() }, 0);
}

#[cfg(all(windows, debug_assertions))]
#[test]
fn ordinary_loopback_follows_the_default_endpoint_through_switches_and_sleep() {
    extern "C" {
        fn rd_audio_test_routing() -> i32;
    }
    assert_eq!(unsafe { rd_audio_test_routing() }, 0);
}

#[tokio::test]
async fn replacing_a_tap_waits_for_the_old_worker_even_after_cancellation() {
    let (started, ready) = tokio::sync::oneshot::channel();
    let (stop, release) = std::sync::mpsc::channel();
    let old = tokio::spawn(async move {
        let worker = start_worker(move || {
            let _ = started.send(());
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        }).await;
        worker.await.unwrap()
    });
    ready.await.unwrap();
    old.abort();
    let mut next = std::pin::pin!(start_worker(|| Ok(())));
    assert!(tokio::time::timeout(Duration::from_millis(30), &mut next).await.is_err());
    stop.send(()).unwrap();
    next.await.await.unwrap().unwrap();
}
