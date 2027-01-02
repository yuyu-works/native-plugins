use super::*;
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Fake {
    default: String,
    devices: BTreeMap<String, Snapshot>,
    writes: Vec<(String, u32, bool)>,
    fail_restore: bool,
    reject_restore_once: bool,
    miss_first_read: bool,
    reads: usize,
    local: bool,
    press_after_save: bool,
    path: PathBuf,
    delay: bool,
    timeout: bool,
    pending: Arc<Mutex<Option<(String, u32, bool)>>>,
    defer_channel: Option<u32>,
    interrupt: bool,
    watching: BTreeMap<String, u32>,
    switch_on_confirm: bool,
    volume_on_confirm: bool,
    trace: Vec<(Option<Vec<u8>>, Snapshot)>,
    trace_enabled: bool,
    saves: usize,
    fail_save: usize,
    on_save: Option<(usize, Snapshot)>,
    now: u64,
}
fn output(muted: bool) -> Snapshot {
    Snapshot {
        mute: vec![(0, muted)],
        volume: vec![42],
    }
}
impl Fake {
    fn checkpoint(&mut self) {
        if self.trace_enabled {
            self.trace
                .push((fs::read(&self.path).ok(), self.devices["a"].clone()));
        }
    }
    fn complete(&mut self) {
        let (id, channel, on) = self.pending.lock().unwrap().take().unwrap();
        self.devices
            .get_mut(&id)
            .unwrap()
            .mute
            .iter_mut()
            .find(|v| v.0 == channel)
            .unwrap()
            .1 = on;
        self.checkpoint();
    }
}
impl Output for Fake {
    fn now_us(&self) -> u64 {
        self.now
    }
    fn persist(&mut self, path: &Path, records: &Records) -> io::Result<()> {
        self.checkpoint();
        self.saves += 1;
        if self.saves == self.fail_save {
            return Err(io::Error::other("disk full"));
        }
        save(path, records)?;
        self.checkpoint();
        if let Some((_, next)) = self.on_save.take_if(|(at, _)| *at == self.saves) {
            self.devices.insert("a".into(), next);
        }
        Ok(())
    }
    fn current(&mut self) -> Option<String> {
        (!self.default.is_empty()).then(|| self.default.clone())
    }
    fn read(&mut self, id: &str, _watch: bool) -> Option<Snapshot> {
        self.reads += 1;
        if self.miss_first_read && self.reads == 1 {
            return None;
        }
        if self.press_after_save && self.path.exists() {
            self.press_after_save = false;
            self.devices.insert(id.into(), output(true));
        }
        self.devices.get(id).cloned()
    }
    fn write(&mut self, id: &str, channel: u32, on: bool) -> bool {
        let saved: Records = serde_json::from_slice(&std::fs::read(&self.path).unwrap()).unwrap();
        assert_eq!(saved[id].applied, self.devices[id]);
        assert!(saved[id]
            .pending
            .as_ref()
            .unwrap()
            .mute
            .contains(&(channel, on)));
        self.checkpoint();
        self.writes.push((id.into(), channel, on));
        if !on && (self.fail_restore || std::mem::take(&mut self.reject_restore_once)) {
            return false;
        }
        assert!(
            self.pending.lock().unwrap().is_none(),
            "overlapping device writes"
        );
        *self.pending.lock().unwrap() = Some((id.into(), channel, on));
        if on && self.defer_channel == Some(channel) {
            self.delay = true;
            self.timeout = true;
        }
        if !self.delay {
            self.complete();
        }
        true
    }
    fn wait_for_write(&mut self) -> bool {
        if self.timeout && self.interrupt {
            self.now += 21_000;
            std::panic::resume_unwind(Box::new("process exit"));
        }
        if self.timeout {
            self.now += 750_000;
            return false;
        }
        if self.delay {
            self.complete();
        }
        if std::mem::take(&mut self.switch_on_confirm) {
            self.default = "b".into();
        }
        if std::mem::take(&mut self.volume_on_confirm) {
            self.devices.get_mut("a").unwrap().volume[0] += 1;
        }
        true
    }
    fn events(&mut self) -> u32 {
        std::mem::take(&mut self.local) as u32
    }
    fn observe(&mut self, id: &str, channel: Option<u32>) {
        if let Some(channel) = channel {
            self.watching.insert(id.into(), channel);
        } else {
            self.watching.remove(id);
        }
    }
    fn detach(&mut self) {}
}
fn setup() -> Controller<Fake> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "rd-mute-{}-{}.json",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let fake = Fake {
        now: 1_000_000,
        default: "a".into(),
        devices: BTreeMap::from([("a".into(), output(false)), ("b".into(), output(false))]),
        path: path.clone(),
        ..Default::default()
    };
    Controller::new(fake, path, false).unwrap()
}
fn start(c: &mut Controller<Fake>) -> Arc<Signal> {
    let s = Arc::new(Signal::default());
    c.request(Some(s.clone()));
    s
}
fn restart(c: Controller<Fake>) -> Controller<Fake> {
    Controller::new(c.output, c.path, false).unwrap()
}
#[test]
fn shared_stream_restores_after_last_listener_or_capture_exit() {
    let mut c = setup();
    assert_eq!(c.state, State::Off);
    let stream = start(&mut c);
    c.request(Some(stream.clone()));
    assert_eq!(c.output.writes.len(), 1);
    assert_eq!(c.state, State::On);
    stream.closed.store(true, Ordering::Release);
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    assert_eq!(c.state, State::Off);
    assert!(!c.path.exists());
}
#[test]
fn local_volume_mute_or_transient_key_wins_even_at_shutdown() {
    for kind in 0..3 {
        let mut c = setup();
        start(&mut c);
        match kind {
            0 => c.output.devices.get_mut("a").unwrap().volume[0] += 1,
            1 => c.output.devices.get_mut("a").unwrap().mute[0].1 = false,
            _ => c.output.local = true,
        }
        c.tick();
        assert_eq!(c.state, State::Local);
        c.output.default = "b".into();
        c.tick();
        c.request(None);
        assert_eq!(c.output.writes.len(), 1);
        assert!(!c.path.exists());
        start(&mut c);
        assert_eq!(c.output.devices["b"], output(true));
        c.request(None);
    }
}
#[test]
fn preserve_existing_mutes_including_per_channel() {
    let mut c = setup();
    c.output.devices.insert("a".into(), output(true));
    start(&mut c);
    c.request(None);
    assert!(c.output.writes.is_empty());
    let mut pair = output(false);
    pair.mute = vec![(1, true), (2, false)];
    c.output.devices.insert("a".into(), pair.clone());
    start(&mut c);
    c.request(None);
    assert_eq!(c.output.devices["a"], pair);
    assert_eq!(
        c.output.writes,
        [("a".into(), 2, true), ("a".into(), 2, false)]
    );
}
#[test]
fn switch_restores_before_muting_and_replug_repairs_even_while_idle() {
    for missing in [false, true] {
        let mut c = setup();
        start(&mut c);
        if missing {
            c.output.devices.remove("a");
        }
        c.output.default = "b".into();
        c.tick();
        if !missing {
            assert_eq!(
                &c.output.writes[1..],
                [("a".into(), 0, false), ("b".into(), 0, true)]
            );
        }
        assert_eq!(c.output.devices["b"], output(true));
        c.request(None);
        assert_eq!(c.path.exists(), missing);
        if missing {
            c.output.devices.insert("a".into(), output(true));
        }
        c.tick();
        assert_eq!(c.output.devices["a"], output(false));
        assert!(!c.path.exists());
    }
}
#[test]
fn failed_journal_never_mutates_and_failed_restore_survives() {
    let mut c = setup();
    c.path = c.path.join("missing");
    start(&mut c);
    assert_eq!(c.state, State::Unsupported);
    assert!(c.output.writes.is_empty());
    let mut c = setup();
    start(&mut c);
    c.output.fail_restore = true;
    c.request(None);
    assert!(c.path.exists());
    c.output.fail_restore = false;
    let c = restart(c);
    assert_eq!(c.output.devices["a"], output(false));
    assert!(!c.path.exists());
}
#[test]
fn restore_only_retries_one_rejected_unmute_and_stops_even_if_offline() {
    for windows in [false, true] {
        for failure in ["once", "always", "offline"] {
            let mut c = setup();
            start(&mut c);
            let mut device = after_exit(c);
            device.reject_restore_once = failure == "once";
            device.fail_restore = failure == "always";
            if failure == "offline" {
                device.devices.remove("a");
            }
            let path = device.path.clone();
            let mut recovery = Controller::new(device, path, windows).unwrap();
            recovery.restore_only(|_, _| panic!("no forward write to wait for"));
            if failure == "offline" {
                assert_eq!(recovery.output.reads, 2);
                assert!(recovery.output.writes.is_empty());
            } else {
                assert_eq!(
                    recovery.output.writes,
                    [("a".into(), 0, false), ("a".into(), 0, false)]
                );
                assert_eq!(recovery.output.devices["a"], output(failure == "always"));
            }
            assert_eq!(recovery.path.exists(), failure != "once");
            if recovery.path.exists() {
                let saved: Records =
                    serde_json::from_slice(&fs::read(&recovery.path).unwrap()).unwrap();
                assert_eq!(saved["a"].before, output(false));
                fs::remove_file(&recovery.path).unwrap();
            }
        }
    }
}

#[test]
fn restore_only_watches_a_pending_mute_found_on_the_final_read() {
    let mut c = setup();
    c.output.defer_channel = Some(0);
    start(&mut c);
    let mut device = after_exit(c);
    device.miss_first_read = true;
    let path = device.path.clone();
    let mut recovery = Controller::new(device, path, false).unwrap();
    let mut waits = 0;
    recovery.restore_only(|output, wait| {
        waits += 1;
        assert_eq!(waits, 1);
        assert_eq!(wait, Duration::from_secs(1));
        assert_eq!(output.watching.get("a"), Some(&0));
        output.now += 1_000_000;
        output.complete();
    });
    assert_eq!(waits, 1);
    assert_eq!(recovery.output.devices["a"], output(false));
    assert!(!recovery.path.exists());
}

#[test]
fn startup_compares_every_setting_and_discards_corruption() {
    for changed in [false, true] {
        let mut c = setup();
        start(&mut c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&c.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        if changed {
            c.output.devices.get_mut("a").unwrap().volume[0] += 1;
        }
        let c = restart(c);
        assert_eq!(c.output.devices["a"].mute[0].1, changed);
        assert!(!c.path.exists());
        std::fs::write(&c.path, b"{").unwrap();
        assert!(!restart(c).path.exists());
    }
}
#[test]
fn loopback_requires_sound_before_testing_and_rolls_back_if_lost() {
    for audible in [false, true] {
        let mut c = setup();
        c.check_loopback = true;
        let signal = start(&mut c);
        c.tick();
        assert!(c.output.writes.is_empty());
        signal.route("a".into(), 0);
        signal.frame(c.output.now - 20_000);
        c.tick();
        assert_eq!(c.output.devices["a"], output(true));
        for _ in 0..15 {
            c.output.now += 20_000;
            if audible {
                signal.frame(c.output.now - 20_000);
            }
        }
        c.tick();
        assert_eq!(c.state, if audible { State::On } else { State::Off });
        assert_eq!(c.output.devices["a"], output(audible));
        c.request(None);
    }
}

fn loopback() -> (Controller<Fake>, Arc<Signal>) {
    let mut c = setup();
    c.check_loopback = true;
    let s = start(&mut c);
    s.route("a".into(), 0);
    (c, s)
}

#[test]
fn a_half_frame_from_before_mute_cannot_prove_loopback() {
    let (mut c, signal) = loopback();
    let mut feed = crate::audio::test_feeder(signal);
    feed(&[0.25; 1920], 970_000);
    feed(&[0.25; 960], 990_000);
    c.tick();
    assert_eq!(c.output.devices["a"], output(true));
    feed(&[0.; 960], 1_000_000);
    for n in 0..15 {
        feed(&[0.; 1920], 1_010_000 + n * 20_000);
    }
    c.output.now += 300_000;
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    c.request(None);
}

#[test]
fn old_endpoint_and_reopened_capture_cannot_validate_a_write() {
    let (mut c, s) = loopback();
    s.frame(c.output.now - 20_000);
    c.tick();
    c.output.default = "b".into();
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    c.output.now += 40_000;
    s.frame(c.output.now - 20_000);
    c.tick();
    assert_eq!(c.output.devices["b"], output(false));
    s.route("b".into(), c.output.now);
    c.output.now += 40_000;
    s.frame(c.output.now - 20_000);
    c.tick();
    assert_eq!(c.output.devices["b"], output(true));
    s.route("b".into(), c.output.now);
    c.output.now += 40_000;
    s.frame(c.output.now - 20_000);
    c.tick();
    assert_eq!(c.output.devices["b"], output(false));
    c.request(None);
}

#[test]
fn complete_new_pcm_from_the_same_capture_validates_the_mute() {
    let (mut c, s) = loopback();
    let mut feed = crate::audio::test_feeder(s);
    feed(&[0.25; 1920], 980_000);
    c.tick();
    for n in 1..=16 {
        feed(&[0.25; 1920], 1_000_000 + n * 20_000);
        c.output.now += 20_000;
        c.tick();
    }
    assert_eq!(c.state, State::On);
    assert_eq!(c.output.writes, [("a".into(), 0, true)]);
    c.request(None);
}

fn advance(c: &mut Controller<Fake>, ms: u64, sound: bool) {
    c.output.now += ms * 1000;
    if sound {
        if let Some(s) = &c.stream {
            s.frame(c.output.now - 20_000);
        }
    }
    c.tick();
}

#[test]
fn verified_loopback_expires_on_reopen_or_route_change_but_not_a_pause() {
    for route in ["same", "round-trip", "switch", "invalidated"] {
        let (mut c, s) = loopback();
        let mut feed = crate::audio::test_feeder(s.clone());
        for _ in 0..2 {
            feed(&[0.25; 1920], c.output.now + 10_000);
            advance(&mut c, 30, false);
        }
        assert_eq!(c.state, State::On);
        for _ in 0..30 {
            feed(&[0.; 1920], c.output.now);
            advance(&mut c, 20, false);
        }
        assert_eq!(c.state, State::On);
        assert_eq!(c.output.writes.len(), 1);

        if route == "round-trip" {
            s.route("b".into(), c.output.now);
        }
        if route == "switch" {
            c.output.default = "b".into();
        }
        let target = c.output.default.clone();
        s.route(
            if route == "invalidated" {
                String::new()
            } else {
                target.clone()
            },
            c.output.now,
        );
        for _ in 0..30 {
            feed(&[0.; 1920], c.output.now);
            advance(&mut c, 20, false);
            assert_eq!(c.state, State::Off, "{route}");
            assert_eq!(c.output.devices["a"], output(false));
            assert_eq!(c.output.devices["b"], output(false));
            assert!(!c.path.exists());
            assert!(c
                .stream
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &s)));
        }
        if route == "invalidated" {
            s.route(target.clone(), c.output.now);
        }
        advance(&mut c, 40, true);
        assert_eq!(c.state, State::Off);
        assert_eq!(c.output.devices[&target], output(true));
        advance(&mut c, 40, true);
        assert_eq!(c.state, State::On);
        c.request(None);
        assert_eq!(c.output.devices[&target], output(false));
    }
}

#[test]
fn a_new_endpoint_with_fresh_sound_cannot_skip_release_after_on() {
    let (mut c, s) = loopback();
    advance(&mut c, 40, true);
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::On);
    c.output.default = "b".into();
    s.route("b".into(), c.output.now);
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::Off);
    assert_eq!(
        c.output.writes,
        [("a".into(), 0, true), ("a".into(), 0, false)]
    );
    assert!(!c.path.exists());
    assert!(c.stream.is_some());
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::Off);
    assert_eq!(c.output.devices["b"], output(true));
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::On);
    c.request(None);
}

#[test]
fn half_second_speech_pause_stays_off_until_proven_audible() {
    let (mut c, _s) = loopback();
    advance(&mut c, 40, true);
    for t in (20..=500).step_by(20) {
        advance(&mut c, 20, false);
        assert_eq!(c.output.devices["a"], output(t < 300));
        assert_eq!(c.state, State::Off);
        assert!(c.stream.is_some());
    }
    advance(&mut c, 20, true);
    assert_eq!(c.state, State::Off);
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::On);
    assert_eq!(c.output.writes.len(), 3);
    c.request(None);
}

#[test]
fn only_two_consecutive_cutoffs_report_unsupported_once() {
    let (mut c, _s) = loopback();
    advance(&mut c, 40, true);
    let mut changes = Vec::new();
    let mut previous = State::Off;
    for (ms, sound) in [
        (300, false),
        (40, true),
        (300, false),
        (40, true),
        (300, true),
    ] {
        advance(&mut c, ms, sound);
        if previous != c.state {
            changes.push(c.state);
            previous = c.state;
        }
        if c.output.writes.len() < 4 {
            assert_eq!(c.state, State::Off);
        }
    }
    assert_eq!(changes, [State::Unsupported]);
    assert_eq!(
        c.output.writes.iter().map(|w| w.2).collect::<Vec<_>>(),
        [true, false, true, false]
    );
    assert!(c.stream.is_none());
    assert_eq!(c.output.devices["a"], output(false));
    assert!(!c.path.exists());
}

#[test]
fn silence_never_cycles_the_speaker_and_breaks_the_cutoff_streak() {
    let (mut c, _s) = loopback();
    for _ in 0..30 {
        advance(&mut c, 100, false);
    }
    assert!(c.output.writes.is_empty());
    advance(&mut c, 40, true);
    advance(&mut c, 300, false);
    advance(&mut c, 40, true);
    advance(&mut c, 300, false);
    for _ in 0..30 {
        advance(&mut c, 100, false);
    }
    assert_eq!(c.output.writes.len(), 4);
    assert_eq!(c.state, State::Off);
    assert!(c.stream.is_some());
    advance(&mut c, 40, true);
    advance(&mut c, 300, false);
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::Off);
    advance(&mut c, 40, true);
    assert_eq!(c.state, State::On);
    c.request(None);
}

#[test]
fn close_or_cancel_stops_both_probe_phases_immediately() {
    for restored in [false, true] {
        for closed in [false, true] {
            let (mut c, s) = loopback();
            advance(&mut c, 40, true);
            if restored {
                advance(&mut c, 300, false);
            }
            if closed {
                s.closed.store(true, Ordering::Release);
                c.tick();
            } else {
                c.request(None);
            }
            assert_eq!(c.output.devices["a"], output(false));
            assert_eq!(c.state, State::Off);
            assert!(c.stream.is_none());
            s.frame(c.output.now + 20_000);
            advance(&mut c, 40, false);
            assert_eq!(c.output.writes.len(), 2);
        }
    }
}

#[test]
fn replug_repairs_old_device_during_new_lease() {
    let mut c = setup();
    start(&mut c);
    c.output.devices.remove("a");
    c.output.default = "b".into();
    c.tick();
    c.output.devices.insert("a".into(), output(true));
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    assert_eq!(c.output.devices["b"], output(true));
    c.request(None);
}

#[test]
fn no_output_refuses_a_new_request() {
    let mut c = setup();
    c.output.default.clear();
    start(&mut c);
    assert_eq!(c.state, State::Unsupported);
    assert!(c.output.writes.is_empty());
}

#[test]
fn local_mute_between_save_and_write_is_not_ours() {
    let mut c = setup();
    c.output.press_after_save = true;
    start(&mut c);
    assert_eq!(c.output.devices["a"], output(true));
    assert!(c.output.writes.is_empty());
    assert_eq!(c.state, State::Local);
    assert!(!c.path.exists());
}

fn stereo() -> Snapshot {
    Snapshot {
        mute: vec![(1, false), (2, false)],
        volume: vec![42, 42],
    }
}

#[test]
fn delayed_hal_finishes_each_write_before_next_channel_off_or_switch() {
    for action in ["second", "off", "switch"] {
        let mut c = setup();
        c.output.delay = true;
        c.output.switch_on_confirm = action == "switch";
        let before = if action == "second" {
            stereo()
        } else {
            output(false)
        };
        c.output.devices.insert("a".into(), before.clone());
        start(&mut c);
        assert!(c.output.pending.lock().unwrap().is_none());
        assert_eq!(c.state, State::On);
        assert!(c.output.devices["a"].mute.iter().all(|v| v.1));
        if action == "switch" {
            c.tick();
            assert_eq!(c.output.devices["a"], before);
            assert_eq!(c.output.devices["b"], output(true));
            assert_eq!(
                &c.output.writes[1..],
                [("a".into(), 0, false), ("b".into(), 0, true)]
            );
        }
        c.request(None);
        assert_eq!(c.output.devices["a"], before);
        assert_eq!(c.output.devices["b"], output(false));
        assert!(!c.path.exists());
    }
}

#[test]
fn late_notification_never_loses_the_journal_or_claims_local() {
    let mut c = setup();
    c.output.delay = true;
    c.output.timeout = true;
    start(&mut c);
    assert_eq!(c.state, State::Unsupported);
    c.request(None);
    c.tick();
    assert!(c.path.exists());
    c.output.complete();
    c.output.timeout = false;
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    assert!(!c.path.exists());
}

#[test]
fn a_late_mute_is_still_restored_after_the_device_was_unreadable() {
    let (mut c, s) = loopback();
    s.frame(c.output.now - 20_000);
    c.output.delay = true;
    c.output.timeout = true;
    c.tick();
    assert_eq!(c.state, State::Unsupported);
    assert_eq!(c.output.writes, [("a".into(), 0, true)]);
    c.output.delay = false;
    c.output.timeout = false;
    c.output.devices.remove("a");
    c.tick();
    c.output.devices.insert("a".into(), output(false));
    c.tick();
    // The accepted mute has not landed yet, so its record must stay.
    assert!(c.path.exists());
    c.output.complete();
    c.tick();
    assert_eq!(c.output.devices["a"], output(false));
    assert!(!c.path.exists());
}

#[test]
fn replug_retries_an_unmute_lost_with_the_device() {
    let mut c = setup();
    start(&mut c);
    c.output.delay = true;
    c.output.timeout = true;
    c.request(None);
    c.output.delay = false;
    c.output.timeout = false;
    c.tick();
    // The accepted write may still land, so nothing else is sent yet.
    assert_eq!(c.output.writes.len(), 2);
    assert!(c.path.exists());
    c.output.pending.lock().unwrap().take();
    c.output.devices.remove("a");
    c.tick();
    assert!(c.path.exists());
    c.output.devices.insert("a".into(), output(true));
    c.tick();
    assert_eq!(c.output.writes.len(), 3);
    assert_eq!(c.output.devices["a"], output(false));
    assert!(!c.path.exists());
}

#[test]
fn absent_notification_or_failed_confirmation_save_keeps_both_images() {
    for timeout in [false, true] {
        let mut c = setup();
        c.output.devices.insert("a".into(), stereo());
        c.output.timeout = timeout;
        if !timeout {
            c.output.fail_save = 2;
        }
        start(&mut c);
        assert_eq!(c.state, State::Unsupported);
        assert_eq!(c.output.writes.len(), 1);
        assert!(c.path.exists());
        c.output.timeout = false;
        let restarted = restart(c);
        assert_eq!(restarted.output.devices["a"], stereo());
        assert!(!restarted.path.exists());
    }
}

#[test]
fn every_stereo_save_and_write_boundary_recovers_after_power_loss() {
    let mut c = setup();
    c.output.devices.insert("a".into(), stereo());
    c.output.trace_enabled = true;
    start(&mut c);
    c.request(None);
    assert_eq!(c.output.writes.len(), 4);
    assert_eq!(c.output.trace.len(), 2 * (4 + 8 + 1));
    for (cut, (file, actual)) in c.output.trace.into_iter().enumerate() {
        for local in [false, true] {
            let mut recovered = setup();
            if let Some(bytes) = &file {
                fs::write(&recovered.path, bytes).unwrap();
            }
            let mut at_boot = actual.clone();
            if local {
                at_boot.volume[0] += 1;
            }
            recovered.output.devices.insert("a".into(), at_boot.clone());
            let (waiting, arrived) = file.as_ref().map_or((false, false), |bytes| {
                let disk: Records = serde_json::from_slice(bytes).unwrap();
                let e = &disk["a"];
                let forward = e.pending.as_ref().filter(|p| {
                    p.mute
                        .iter()
                        .zip(&e.applied.mute)
                        .any(|(new, old)| new.1 && !old.1)
                });
                (
                    forward.is_some() && e.applied.mute == actual.mute,
                    forward.is_some_and(|p| p.mute == actual.mute),
                )
            });
            let mut recovered = restart(recovered);
            if waiting {
                assert!(recovered.path.exists(), "at {cut}");
                advance(&mut recovered, 30_000, false);
            }
            if local && !waiting && !arrived {
                assert!(recovered.output.writes.is_empty(), "at {cut}");
                assert_eq!(recovered.output.devices["a"], at_boot);
            } else {
                let mut expected = stereo();
                expected.volume = at_boot.volume;
                assert_eq!(recovered.output.devices["a"], expected, "at {cut}");
            }
            assert!(!recovered.path.exists(), "at {cut}");
        }
    }
}

#[test]
fn restore_stops_on_either_failed_save_and_preserves_remaining_channels() {
    for step in 1..=4 {
        let mut c = setup();
        c.output.devices.insert("a".into(), stereo());
        start(&mut c);
        c.output.fail_save = c.output.saves + step;
        c.request(None);
        assert_eq!(c.output.writes.len(), 2 + step / 2);
        assert!(c.path.exists());
        let recovered = restart(c);
        assert_eq!(recovered.output.devices["a"], stereo());
        assert!(!recovered.path.exists());
    }
}

#[test]
fn volume_change_at_ack_stops_before_the_second_channel() {
    for restoring in [false, true] {
        let mut c = setup();
        c.output.devices.insert("a".into(), stereo());
        c.output.delay = true;
        c.output.volume_on_confirm = !restoring;
        start(&mut c);
        if restoring {
            c.output.volume_on_confirm = true;
            c.request(None);
        } else {
            assert_eq!(c.state, State::Local);
        }
        c.tick();
        assert_eq!(c.output.writes.len(), if restoring { 3 } else { 1 });
        assert!(!c.path.exists());
    }
}

#[test]
fn restore_continues_when_another_channel_returns_but_yields_to_a_person() {
    // (restore save after which it happens, both mutes, volume change, later
    // writes). The first save precedes channel 1, the third precedes channel 2.
    for (step, mutes, volume, writes) in [
        (1, [false, true], 0, vec![2]),
        (1, [true, false], 0, vec![1]),
        (1, [false, false], 0, vec![]),
        (3, [false, false], 0, vec![1]),
        (1, [false, true], 1, vec![]),
        (3, [true, true], 0, vec![1]),
    ] {
        let mut c = setup();
        c.output.devices.insert("a".into(), stereo());
        start(&mut c);
        let mut next = stereo();
        next.mute[0].1 = mutes[0];
        next.mute[1].1 = mutes[1];
        next.volume[0] += volume;
        c.output.on_save = Some((c.output.saves + step, next.clone()));
        c.request(None);
        assert!(c.output.on_save.is_none());
        let person = volume != 0 || mutes == [true, true];
        assert_eq!(
            c.output.devices["a"],
            if person { next } else { stereo() },
            "{step} {mutes:?}"
        );
        assert_eq!(
            c.output.writes[2..].iter().map(|w| w.1).collect::<Vec<_>>(),
            writes
        );
        assert!(!c.path.exists());
    }
}

// Drop the controller and every observation. The device and its accepted write
// live independently, including when the process disappears mid-notification.
fn after_exit(c: Controller<Fake>) -> Fake {
    Fake {
        default: c.output.default,
        devices: c.output.devices,
        pending: c.output.pending,
        path: c.path,
        now: c.output.now,
        ..Default::default()
    }
}

fn reboot(c: Controller<Fake>) -> Controller<Fake> {
    let device = after_exit(c);
    let path = device.path.clone();
    Controller::new(device, path, false).unwrap()
}

#[test]
fn accepted_mute_survives_exit_before_ack_timeout_and_volume_change() {
    let mut partly_muted = stereo();
    partly_muted.mute[1].1 = true;
    for (original, channel) in [
        (output(false), 0),
        (stereo(), 1),
        (stereo(), 2),
        (partly_muted, 1),
    ] {
        for timing in [
            "exit",
            "timeout-restart",
            "volume",
            "restart-volume",
            "offline-volume",
            "refused-offline-volume",
        ] {
            let offline = timing.ends_with("offline-volume");
            let mut c = setup();
            let queue = c.output.pending.clone();
            c.output.devices.insert("a".into(), original.clone());
            c.output.defer_channel = Some(channel);
            c.output.interrupt = timing == "exit";
            let sent = c.output.now;
            if c.output.interrupt {
                let exit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| start(&mut c)));
                assert_eq!(
                    *exit.err().unwrap().downcast::<&str>().unwrap(),
                    "process exit"
                );
                assert_eq!(c.output.now - sent, 21_000);
            } else {
                start(&mut c);
                assert_eq!(c.output.now - sent, 750_000);
            }
            if timing != "volume" && !offline {
                c = reboot(c);
            } else {
                c.output.delay = false;
                c.output.timeout = false;
            }
            assert!(c.path.exists());
            let mut expected = original.clone();
            if timing.ends_with("volume") {
                expected.volume[0] += 5;
                c.output.devices.get_mut("a").unwrap().volume = expected.volume.clone();
            }
            c.output.now = sent + if offline { 1_750_000 } else { 4_999_000 };
            c.tick();
            assert!(c.path.exists());
            assert_eq!(c.output.watching.get("a"), Some(&channel));
            assert!(queue.lock().unwrap().is_some());
            if offline {
                let mut device = after_exit(c);
                device.now = sent + 5_000_000;
                device.complete();
                assert!(device.path.exists());
                assert_ne!(device.devices["a"].mute, original.mute);
                device.now = sent + 34_000_000;
                device.reject_restore_once = timing == "refused-offline-volume";
                let path = device.path.clone();
                c = Controller::new(device, path, false).unwrap();
                if timing == "refused-offline-volume" {
                    // The refused unmute is journaled at the new volume.
                    assert_ne!(c.output.devices["a"].mute, original.mute);
                    assert!(c.path.exists());
                    c = reboot(c);
                }
            } else {
                c.output.now += 1_000;
                c.output.complete();
                c.tick();
            }
            assert_eq!(c.output.devices["a"], expected);
            assert!(!c.path.exists());
            assert!(c.output.watching.is_empty());
        }
    }
}

#[test]
fn unsent_intent_expires_after_thirty_seconds_and_restart_rearms_it() {
    let mut c = setup();
    c.output.defer_channel = Some(0);
    start(&mut c);
    c.output.pending.lock().unwrap().take(); // Same disk state as a crash just before submit.
    c = reboot(c);
    advance(&mut c, 29_999, false);
    c.finish(State::Off);
    assert!(c.path.exists());
    c = reboot(c);
    advance(&mut c, 29_999, false);
    assert!(c.path.exists());
    advance(&mut c, 1, false);
    assert!(!c.path.exists());
    assert_eq!(c.output.devices["a"], output(false));
    assert!(c.output.writes.is_empty());
    assert!(c.output.watching.is_empty());
}

#[test]
fn a_new_request_waits_for_the_late_write_and_can_be_cancelled() {
    for cancel in [false, true] {
        let mut c = setup();
        c.output.defer_channel = Some(0);
        start(&mut c);
        c = reboot(c);
        start(&mut c);
        assert_eq!(c.state, State::Off);
        assert!(c.stream.is_some());
        assert!(c.output.writes.is_empty());
        if cancel {
            c.request(None);
        }
        c.output.complete();
        c.tick();
        assert_eq!(c.output.writes[0], ("a".into(), 0, false));
        assert_eq!(c.state, if cancel { State::Off } else { State::On });
        c.request(None);
        assert_eq!(c.output.devices["a"], output(false));
        assert!(!c.path.exists());
    }
}
