//! The host aggregates viewer requests. This worker owns the one output lease for
//! the shared tap, including recovery when neither a viewer nor a tap exists.
use rd_protocol::{stdio::MuteState as State, PluginStdioMessage};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
mod native;
#[cfg(test)]
mod tests;

#[derive(Default)]
pub struct Signal {
    pub closed: AtomicBool,
    source: Mutex<Source>,
}
#[derive(Default)]
struct Source {
    endpoint: String,
    since: u64,
    level: Level,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Level {
    generation: u64,
    pub(crate) audible: Option<u64>,
}
impl Signal {
    #[cfg(any(windows, test))]
    pub fn route(&self, endpoint: String, since: u64) {
        let mut s = self.source.lock().unwrap();
        s.endpoint = endpoint;
        s.since = since;
        s.level.generation = s.level.generation.wrapping_add(1);
        s.level.audible = None;
    }
    pub fn frame(&self, first: u64) {
        let mut s = self.source.lock().unwrap();
        if first > s.since {
            s.level.audible = Some(first);
        }
    }
    pub(crate) fn latest(&self, id: &str) -> Option<Level> {
        let s = self.source.lock().unwrap();
        (s.endpoint == id).then_some(s.level)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Snapshot {
    mute: Vec<(u32, bool)>,
    // Exact scalar bits. They are compared, never written.
    volume: Vec<u32>,
}
impl Snapshot {
    // Whether `next` differs only by channels that are back at their original mute.
    fn only_returned(&self, next: &Self, before: &Self) -> bool {
        self.volume == next.volume
            && self.mute.len() == next.mute.len()
            && next
                .mute
                .iter()
                .zip(self.mute.iter().zip(&before.mute))
                .all(|(now, (old, original))| now == old || now == original)
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    before: Snapshot,
    // Old journals contain only the original and the last applied value.
    applied: Snapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Snapshot>,
    #[serde(skip)]
    wait_until: Option<u64>,
    #[serde(skip)]
    awaiting_change: bool,
}
impl Entry {
    // Only an unconfirmed forward write can turn a still audible output silent.
    fn pending_mute(&self) -> Option<u32> {
        self.pending
            .as_ref()?
            .mute
            .iter()
            .zip(&self.applied.mute)
            .find_map(|(&(channel, next), &(_, current))| (next && !current).then_some(channel))
    }
    fn valid(&self) -> bool {
        let matches = |s: &Snapshot| {
            self.before.volume == s.volume
                && !self.before.mute.is_empty()
                && self.before.mute.len() == s.mute.len()
                && self
                    .before
                    .mute
                    .iter()
                    .zip(&s.mute)
                    .all(|((a, was), (b, now))| a == b && (!was || *now))
        };
        matches(&self.applied)
            && self.pending.as_ref().is_none_or(|next| {
                matches(next)
                    && next
                        .mute
                        .iter()
                        .zip(&self.applied.mute)
                        .filter(|(a, b)| a != b)
                        .count()
                        == 1
            })
    }
}
type Records = BTreeMap<String, Entry>;

trait Output {
    fn now_us(&self) -> u64 {
        crate::platform::capture_clock_us()
    }
    fn current(&mut self) -> Option<String>;
    fn read(&mut self, id: &str, watch: bool) -> Option<Snapshot>;
    fn write(&mut self, id: &str, channel: u32, on: bool) -> bool;
    fn wait_for_write(&mut self) -> bool {
        true
    }
    fn observe(&mut self, _id: &str, _channel: Option<u32>) {}
    fn persist(&mut self, path: &Path, records: &Records) -> io::Result<()> {
        save(path, records)
    }
    fn events(&mut self) -> u32;
    fn detach(&mut self);
}

fn save(path: &Path, records: &Records) -> io::Result<()> {
    if records.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(0x40000000 | 0x40000); // GENERIC_WRITE | WRITE_DAC
    }
    let mut file = options.open(&temp)?;
    let result = (|| {
        #[cfg(windows)]
        native::private(&file)?;
        file.write_all(&serde_json::to_vec(records)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        fs::File::open(path.parent().unwrap())?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[derive(Clone, Copy)]
struct Probe {
    generation: u64,
    since: u64,
    restored: bool,
    strikes: u8,
}
impl Probe {
    fn deadline(self) -> u64 {
        self.since
            .saturating_add(if self.restored { 200_000 } else { 300_000 })
    }
}

struct Controller<T> {
    output: T,
    path: PathBuf,
    records: Records,
    active: Option<(String, Snapshot)>,
    stream: Option<Arc<Signal>>,
    state: State,
    check_loopback: bool,
    verify: Option<Probe>,
    // The evidence belongs to the active endpoint and this capture generation.
    verified_generation: Option<u64>,
}
const SETTLE_US: u64 = 30_000_000;

impl<T: Output> Controller<T> {
    fn new(output: T, path: PathBuf, check_loopback: bool) -> io::Result<Self> {
        let records = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Records>(&bytes) {
                Ok(r) if r.values().all(Entry::valid) => r,
                _ => {
                    fs::remove_file(&path)?;
                    Records::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Records::new(),
            Err(e) => return Err(e),
        };
        let mut c = Self {
            output,
            path,
            records,
            active: None,
            stream: None,
            state: State::Off,
            check_loopback,
            verify: None,
            verified_generation: None,
        };
        c.recover();
        Ok(c)
    }

    fn journal(&mut self, id: &str, entry: Option<Entry>) -> Result<(), State> {
        let previous = match entry {
            Some(value) => self.records.insert(id.into(), value),
            None => self.records.remove(id),
        };
        if self.output.persist(&self.path, &self.records).is_err() {
            self.records.remove(id);
            if let Some(old) = previous {
                self.records.insert(id.into(), old);
            }
            return Err(State::Unsupported);
        }
        Ok(())
    }

    fn forget(&mut self, id: &str) {
        if self.records.contains_key(id) {
            let _ = self.journal(id, None);
        }
    }

    // Journal the two possible crash images on both the forward and reverse paths.
    // Nothing else can start a write while this worker is waiting for HAL.
    fn change(
        &mut self,
        id: &str,
        before: &Snapshot,
        actual: &mut Snapshot,
        index: usize,
        on: bool,
    ) -> Result<u64, State> {
        let mut next = actual.clone();
        next.mute[index].1 = on;
        let mut entry = Entry {
            before: before.clone(),
            applied: actual.clone(),
            pending: Some(next.clone()),
            wait_until: None,
            awaiting_change: false,
        };
        self.journal(id, Some(entry.clone()))?;
        let current = self.output.read(id, false).ok_or(State::Unsupported)?;
        if !on && current != *actual && actual.only_returned(&current, before) {
            // Less is left to restore. The caller continues from this reading.
            *actual = current;
            return Ok(self.output.now_us());
        }
        if current != *actual || (on && self.output.events() & 1 != 0) {
            // A local key may have produced the exact value we intended to set.
            return Err(State::Local);
        }
        if !self.output.write(id, next.mute[index].0, on) {
            return Err(State::Unsupported);
        }
        let notified = self.output.wait_for_write();
        let written = self.output.now_us();
        let readback = self.output.read(id, false);
        if !notified || readback.is_none() || readback.as_ref() == Some(&*actual) {
            // A late write may still land. Never discard the intent just because
            // a queued close or idle retry still sees the old value.
            if !self.check_loopback && on {
                self.watch(id, next.mute[index].0);
            } else {
                self.records.get_mut(id).unwrap().awaiting_change = true;
            }
            return Err(State::Unsupported);
        }
        if readback.as_ref() != Some(&next) || (on && self.output.events() & 1 != 0) {
            return Err(State::Local);
        }
        *actual = next;
        entry.applied = actual.clone();
        entry.pending = None;
        self.journal(id, Some(entry))?;
        Ok(written)
    }

    fn restore(
        &mut self,
        id: &str,
        before: &Snapshot,
        actual: &mut Snapshot,
    ) -> Result<u64, State> {
        let mut written = 0;
        // Every pass either writes one channel or finds another already restored.
        while let Some(i) = (0..before.mute.len()).find(|&i| actual.mute[i] != before.mute[i]) {
            written = self.change(id, before, actual, i, before.mute[i].1)?;
        }
        self.journal(id, None)?;
        Ok(written)
    }

    fn watch(&mut self, id: &str, channel: u32) -> u64 {
        if let Some(until) = self.records[id].wait_until {
            return until;
        }
        self.output.observe(id, Some(channel));
        let until = self.output.now_us().saturating_add(SETTLE_US);
        self.records.get_mut(id).unwrap().wait_until = Some(until);
        until
    }

    fn pending_wait(&self) -> Option<Duration> {
        self.records
            .values()
            .filter_map(|entry| entry.wait_until)
            .min()
            .map(|until| {
                Duration::from_micros(until.saturating_sub(self.output.now_us()).min(1_000_000))
            })
    }

    // Startup already tried once. Give a refused restore one final read, and
    // follow any pending mute that only became visible on that read.
    fn restore_only(&mut self, mut wait: impl FnMut(&mut T, Duration)) {
        let mut retried = false;
        while !self.records.is_empty() {
            match self.pending_wait() {
                Some(delay) => wait(&mut self.output, delay),
                None if !retried => retried = true,
                None => break,
            }
            self.recover();
        }
    }

    fn recover(&mut self) {
        for id in self.records.keys().cloned().collect::<Vec<_>>() {
            if self.active.as_ref().is_some_and(|a| a.0 == id) {
                continue;
            }
            let Some(mut actual) = self.output.read(&id, false) else {
                let entry = self.records.get_mut(&id).unwrap();
                // Retry an unmute lost with the device. A late mute may still land.
                if entry.pending_mute().is_none() {
                    entry.awaiting_change = false;
                }
                if entry.wait_until.take().is_some() {
                    self.output.observe(&id, None);
                }
                continue;
            };
            let mut entry = self.records[&id].clone();
            if actual == entry.applied && entry.awaiting_change {
                continue;
            }
            if let Some(channel) = entry.pending_mute().filter(|_| !self.check_loopback) {
                if actual.mute == entry.applied.mute
                    && self.output.now_us() < self.watch(&id, channel)
                {
                    continue;
                }
                if self
                    .records
                    .get_mut(&id)
                    .unwrap()
                    .wait_until
                    .take()
                    .is_some()
                {
                    self.output.observe(&id, None);
                }
                // The write may have landed while we were down. Only a pending
                // forward mute can match by layout alone, even without a timer.
                if actual.mute != entry.applied.mute
                    && !entry
                        .pending
                        .as_ref()
                        .is_some_and(|s| s.mute == actual.mute)
                {
                    self.forget(&id);
                    continue;
                }
                entry.before.volume.clone_from(&actual.volume);
            } else if actual != entry.applied && entry.pending.as_ref() != Some(&actual) {
                self.forget(&id);
                continue;
            }
            if let Err(State::Local) = self.restore(&id, &entry.before, &mut actual) {
                self.forget(&id);
            }
        }
    }

    fn release(&mut self, local: bool) {
        self.verify = None;
        self.verified_generation = None;
        if let Some((id, _)) = self.active.take() {
            if local || self.output.events() & 1 != 0 {
                self.forget(&id);
            }
            self.output.detach();
        }
        self.recover();
    }
    fn finish(&mut self, state: State) {
        self.stream = None;
        self.release(state == State::Local);
        self.state = state;
    }
    fn request(&mut self, stream: Option<Arc<Signal>>) {
        if stream.is_none() {
            self.finish(State::Off);
            return;
        }
        if let (Some(old), Some(new)) = (&self.stream, &stream) {
            if !Arc::ptr_eq(old, new) {
                self.finish(State::Off);
            }
        }
        if self.stream.is_none() && self.output.current().is_none() {
            self.finish(State::Unsupported);
            return;
        }
        self.stream = stream;
        self.tick();
    }
    fn apply(&mut self, id: &str, mut snapshot: Snapshot) -> Result<u64, State> {
        let before = snapshot.clone();
        let mut written = 0;
        for i in 0..snapshot.mute.len() {
            if !snapshot.mute[i].1 {
                written = self.change(id, &before, &mut snapshot, i, true)?;
            }
        }
        self.active = Some((id.into(), snapshot));
        Ok(written)
    }
    fn tick(&mut self) {
        let Some(stream) = self.stream.clone() else {
            self.recover();
            return;
        };
        if stream.closed.load(Ordering::Acquire) {
            self.finish(State::Off);
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|(id, _)| self.records.keys().any(|key| key != id))
        {
            self.recover();
        }
        let events = self.output.events();
        let current = self.output.current();
        if let Some((id, expected)) = &self.active {
            let actual = self.output.read(id, false);
            if events & 1 != 0 || actual.as_ref().is_some_and(|v| v != expected) {
                self.finish(State::Local);
                return;
            }
            if self.verified_generation.is_some_and(|generation| {
                current.as_ref() != Some(id)
                    || stream
                        .latest(id)
                        .is_none_or(|level| level.generation != generation)
            }) {
                self.release(false);
                self.state = State::Off;
                return;
            }
            if current.as_ref() == Some(id) && actual.is_some() {
                if self.state == State::Off {
                    self.probe(id.clone(), expected.clone(), &stream);
                }
                return;
            }
            self.release(false);
            self.state = State::Off;
        }
        self.recover();
        if self
            .records
            .values()
            .any(|record| record.wait_until.is_some())
        {
            self.state = State::Off;
            return;
        }
        let Some(id) = current else { return };
        if self.records.contains_key(&id) {
            self.finish(State::Unsupported);
            return;
        }
        let Some(snapshot) = self.output.read(&id, true) else {
            self.output.detach();
            self.finish(State::Unsupported);
            return;
        };
        self.active = Some((id.clone(), snapshot.clone()));
        self.begin(id, snapshot, &stream, 0);
    }

    // Stay externally off throughout the trial. A quiet interval alone never
    // establishes that the endpoint also muted the listening side.
    fn probe(&mut self, id: String, mut snapshot: Snapshot, stream: &Signal) {
        let Some(probe) = self.verify else {
            return self.begin(id, snapshot, stream, 0);
        };
        let Some(level) = stream
            .latest(&id)
            .filter(|l| l.generation == probe.generation)
        else {
            self.release(false);
            return;
        };
        let heard = level
            .audible
            .is_some_and(|first| first > probe.since && first < probe.deadline());
        if !heard && self.output.now_us() < probe.deadline() {
            return;
        }
        self.verify = None;
        if probe.restored {
            if heard && probe.strikes == 1 {
                self.finish(State::Unsupported);
            } else {
                // If the source itself stopped, arm again without a strike.
                self.begin(id, snapshot, stream, u8::from(heard));
            }
        } else if heard {
            self.verified_generation = Some(probe.generation);
            self.state = State::On;
        } else {
            let before = self.records[&id].before.clone();
            match self.restore(&id, &before, &mut snapshot) {
                Ok(since) => {
                    self.active = Some((id, snapshot));
                    self.verify = Some(Probe {
                        since,
                        restored: true,
                        ..probe
                    });
                }
                Err(state) => self.failed(state),
            }
        }
    }

    fn failed(&mut self, state: State) {
        self.verify = None;
        if state == State::Local {
            self.finish(state);
        } else {
            // Stop at the failed boundary. Later recovery reconciles the last
            // durable pair with the device before attempting another write.
            self.output.detach();
            self.active = None;
            self.stream = None;
            self.state = state;
        }
    }

    fn begin(&mut self, id: String, snapshot: Snapshot, stream: &Signal, strikes: u8) {
        let change = snapshot.mute.iter().any(|v| !v.1);
        let level = stream.latest(&id).filter(|l| {
            l.audible
                .is_some_and(|first| self.output.now_us().saturating_sub(first) < 100_000)
        });
        if self.check_loopback && change && level.is_none() {
            // A post-fader tap cannot tell "still quiet" from "muted by us".
            // Arm the request and wait for a baseline before touching the endpoint.
            self.state = State::Off;
            return;
        }
        let written = match self.apply(&id, snapshot) {
            Ok(written) => written,
            Err(state) => return self.failed(state),
        };
        if self.check_loopback && change {
            self.verify = Some(Probe {
                generation: level.unwrap().generation,
                since: written,
                restored: false,
                strikes,
            });
            self.state = State::Off;
        } else {
            self.state = State::On;
        }
    }
}

enum Command {
    Set(Option<Arc<Signal>>),
    #[cfg(target_os = "macos")]
    Recheck,
    Stop,
}
pub struct Worker {
    tx: mpsc::Sender<Command>,
    join: std::thread::JoinHandle<()>,
}
impl Worker {
    // Recovery-only starts have no stream bus and must not start capture. Wait
    // only for actual pending writes, never for a disconnected device.
    pub fn restore_only() {
        let Some(dir) = std::env::var_os("YUYU_RD_DATA_DIR") else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let path = PathBuf::from(dir).join("audio-mute.json");
        let Ok(mut c) = Controller::new(native::System::new(tx), path, cfg!(windows)) else {
            return;
        };
        c.restore_only(|_, wait| {
            let _ = rx.recv_timeout(wait);
        });
    }

    pub fn start(writer: rd_ipc::StdioWriter) -> Option<Self> {
        let path = PathBuf::from(std::env::var_os("YUYU_RD_DATA_DIR")?).join("audio-mute.json");
        let (tx, rx) = mpsc::channel();
        let events = tx.clone();
        let join = std::thread::spawn(move || {
            let Ok(mut c) = Controller::new(native::System::new(events), path, cfg!(windows))
            else {
                return;
            };
            loop {
                let old = c.state;
                let wait = if let Some(probe) = c.verify {
                    Duration::from_micros(
                        probe
                            .deadline()
                            .saturating_sub(c.output.now_us())
                            .min(20_000),
                    )
                } else if let Some(wait) = c.pending_wait().filter(|_| c.active.is_none()) {
                    wait
                } else if c.stream.is_some() && c.state == State::Off {
                    Duration::from_millis(20)
                } else if c.stream.is_some() {
                    Duration::from_millis(120)
                } else {
                    Duration::from_secs(1)
                };
                let reply = match rx.recv_timeout(wait) {
                    Ok(Command::Set(s)) => {
                        c.request(s);
                        true
                    }
                    #[cfg(target_os = "macos")]
                    Ok(Command::Recheck) => {
                        c.tick();
                        false
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        c.tick();
                        false
                    }
                    _ => break,
                };
                if (reply || old != c.state)
                    && writer
                        .send(&PluginStdioMessage::RdAudioMuteState { state: c.state })
                        .is_err()
                {
                    break;
                }
            }
            c.finish(State::Off);
        });
        Some(Self { tx, join })
    }
    pub fn set(&self, stream: Option<Arc<Signal>>) -> bool {
        self.tx.send(Command::Set(stream)).is_ok()
    }
    pub fn stop(self) {
        let _ = self.tx.send(Command::Stop);
        let _ = self.join.join();
    }
}
