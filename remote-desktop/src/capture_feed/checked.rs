//! A capture whose source is tied to the current console and power state.
//! The worker owns the native handle, including teardown, so the viewer can
//! revoke an attempt while any of the native calls are still in progress.
use super::*;

#[cfg(test)]
mod tests;

const POLL: Duration = Duration::from_millis(50);
const MAX_STARTS: u32 = 5;
const BUDGET: Duration = Duration::from_secs(30);
const SLOW_RETRY: Duration = Duration::from_secs(15);
const ASK_GAP: Duration = Duration::from_secs(1);

// CaptureState.swift packs the phase in the low byte and a change counter above it.
const DESKTOP: u8 = 0;
const LOCK_SCREEN: u8 = 1;
const LOCKING: u8 = 2;
const UNLOCKING: u8 = 3;
const ASLEEP: u8 = 4;
const UNKNOWN: u8 = 5;

fn ready(state: u64) -> bool {
    matches!(state as u8, DESKTOP | LOCK_SCREEN)
}

struct Recovery {
    fast_until: Option<Instant>,
    due: Instant,
    // The earliest a viewer may bring the next slow attempt.
    ask_from: Instant,
    failures: u32,
}

impl Recovery {
    fn new(now: Instant) -> Self {
        Self {
            fast_until: Some(now + BUDGET),
            due: now,
            ask_from: now,
            failures: 0,
        }
    }

    fn delay(&self, base: Duration) -> Duration {
        base * (1 << self.failures.min(MAX_BACKOFF_SHIFT))
    }

    fn started(&mut self, now: Instant) {
        if let Some(end) = self.fast_until {
            self.due = (now + self.delay(FIRST_FRAME_TIMEOUT)).min(end);
        }
    }

    // Slow attempts share one pause and keep the next deadline set at launch.
    fn retry(&mut self, now: Instant) {
        let Some(end) = self.fast_until else {
            return;
        };
        let delay = self.delay(RESTART_DELAY);
        self.failures += 1;
        if self.failures >= MAX_STARTS || now >= end {
            self.fast_until = None;
            self.due = now + SLOW_RETRY;
        } else {
            self.due = (now + delay).min(end);
        }
    }

    // A viewer asked again. Fast attempts already follow their own schedule.
    fn ask(&mut self, now: Instant) {
        if self.fast_until.is_none() {
            self.due = self.due.min(now.max(self.ask_from));
        }
    }
}

// Only an explicit permission denial is forwarded as an error. A cancelled
// sender represents a failed attempt and uses the same budget as an early stop.
type Opened = Result<(u8, mpsc::Receiver<CaptureEvent>), String>;

pub(super) struct Checked {
    backend: Arc<dyn PlatformBackend>,
    target: CaptureTarget,
    pub(super) state: u64,
    // A concurrent poll's expected index while opening, then the stream's own index.
    pub(super) index: Option<u8>,
    pub(super) interrupted: Arc<Semaphore>,
    pub(super) overdue: bool,
    pause: Option<&'static str>,
    tell_at: Option<Instant>,
    recovery: Option<Recovery>,
    worker: Option<std::thread::JoinHandle<()>>,
    changes: Option<tokio::sync::watch::Sender<CaptureTarget>>,
    opening: Option<oneshot::Receiver<Opened>>,
    events: Option<mpsc::Receiver<CaptureEvent>>,
}

impl Checked {
    pub(super) fn new(
        backend: Arc<dyn PlatformBackend>,
        target: CaptureTarget,
        state: u64,
    ) -> Self {
        let mut capture = Self {
            backend,
            target,
            state,
            index: None,
            interrupted: Arc::new(Semaphore::new(0)),
            overdue: false,
            pause: None,
            tell_at: None,
            recovery: None,
            worker: None,
            changes: None,
            opening: None,
            events: None,
        };
        capture.reset(state, Instant::now());
        capture
    }

    fn current_state(&self) -> u64 {
        self.backend
            .capture_state(self.target.display_id)
            .unwrap_or(UNKNOWN.into())
    }

    pub(super) fn is_current(&self) -> bool {
        self.events
            .as_ref()
            .is_some_and(|events| !events.is_closed())
            && self.recovery.is_none()
            && !self.interrupted.is_closed()
            && self.state == self.current_state()
    }

    pub(super) fn set_target(&mut self, target: CaptureTarget) {
        let previous = self.target;
        if previous == target {
            return;
        }
        self.target = target;
        if previous.display_id != target.display_id {
            self.reset(self.current_state(), Instant::now());
        } else if let Some(tx) = &self.changes {
            if tx.send(target).is_err() {
                self.interrupted.close();
            }
        }
    }

    // A poll may lead a native restart or confirm the index that restart already found.
    pub(super) fn renumber(&mut self, index: u8) {
        if self.changes.is_none() || self.index == Some(index) {
            return;
        }
        if self.opening.is_some() {
            self.index = Some(index);
        } else {
            self.retire_index();
        }
    }

    fn retire_index(&mut self) {
        let now = Instant::now();
        if let Some(wait) = &mut self.recovery {
            // Still waiting for a first picture. Keep the existing pause and recovery budget.
            wait.due = now;
            self.stop();
        } else {
            self.reset(self.current_state(), now);
        }
    }

    pub(super) fn retry(&mut self) {
        if self.changes.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some(wait) = &mut self.recovery {
            wait.ask(now);
        } else if ready(self.state) {
            self.reset(self.current_state(), now);
        }
    }

    fn stop(&mut self) {
        self.interrupted.close();
        self.index = None;
        self.events = None;
        self.opening = None;
        self.changes = None;
    }

    fn reset(&mut self, state: u64, now: Instant) {
        self.stop();
        self.state = state;
        self.pause = Some(match state as u8 {
            DESKTOP | UNLOCKING => "unlocked",
            LOCK_SCREEN | LOCKING => "locked",
            ASLEEP => "sleep",
            _ => "waiting",
        });
        self.overdue = false;
        self.tell_at =
            (ready(state) || state as u8 == UNKNOWN).then_some(now + FIRST_FRAME_TIMEOUT);
        self.recovery = ready(state).then(|| Recovery::new(now));
    }

    fn fail(&mut self, now: Instant) -> Option<FeedEvent> {
        self.stop();
        if let Some(wait) = &mut self.recovery {
            wait.retry(now);
            if wait.fast_until.is_none() {
                return None;
            }
        } else {
            // A stream that had a picture starts a new recovery immediately.
            self.recovery = Some(Recovery::new(now));
            self.tell_at = Some(now + FIRST_FRAME_TIMEOUT);
        }
        Some(FeedEvent::Paused("interrupted"))
    }

    fn start(&mut self) {
        // A slow native reconfiguration only needs the most recent target.
        let (tx, mut rx) = tokio::sync::watch::channel(self.target);
        let runtime = tokio::runtime::Handle::current();
        let (result, opening) = oneshot::channel();
        let backend = self.backend.clone();
        let state = self.state;
        let target = self.target;
        self.interrupted = Arc::new(Semaphore::new(0));
        let interrupted = self.interrupted.clone();
        self.changes = Some(tx);
        self.opening = Some(opening);
        self.worker = std::thread::Builder::new()
            .name("yuyu-rd-capture".into())
            .spawn(move || {
                if interrupted.is_closed()
                    || backend.capture_state(target.display_id) != Some(state)
                {
                    return;
                }
                // Resolve the physical display on the worker, independently of the host poll.
                let Some(display) = backend
                    .list_displays()
                    .into_iter()
                    .find(|d| d.id == target.display_id)
                else {
                    return;
                };
                if interrupted.is_closed()
                    || backend.capture_state(target.display_id) != Some(state)
                {
                    return;
                }
                let (mut stream, events) =
                    match backend.start_checked_capture(target, state, interrupted.clone()) {
                        Ok(pair) => pair,
                        Err(message) => {
                            if !backend.probe_permissions().screen_recording {
                                let _ = result.send(Err(message));
                            }
                            return;
                        }
                    };
                if result.send(Ok((display.index, events))).is_err() {
                    return;
                }
                while runtime.block_on(rx.changed()).is_ok() {
                    let latest = *rx.borrow_and_update();
                    if interrupted.is_closed() {
                        break;
                    }
                    if stream
                        .reconfigure(latest.width, latest.height, latest.fps, latest.local_cursor)
                        .is_err()
                    {
                        interrupted.close();
                        break;
                    }
                }
            })
            .ok();
    }

    fn advance(&mut self, now: Instant) -> Option<FeedEvent> {
        let state = self.current_state();
        if state != self.state {
            self.reset(state, now);
        }
        if let Some(reason) = self.pause.take() {
            return Some(FeedEvent::Paused(reason));
        }
        if self.changes.is_some() && self.interrupted.is_closed()
            || self.events.as_ref().is_some_and(mpsc::Receiver::is_closed)
        {
            return self.fail(now);
        }
        if self.tell_at.is_some_and(|at| now >= at) {
            self.tell_at = None;
            if state as u8 == UNKNOWN && !self.backend.probe_permissions().screen_recording {
                return Some(FeedEvent::Lost("Screen recording is unavailable".into()));
            }
            self.overdue = true;
            return Some(FeedEvent::Waiting);
        }
        let recovery = self.recovery.as_mut()?;
        if now >= recovery.due {
            if self.changes.is_some() || recovery.fast_until.is_some_and(|end| now >= end) {
                return self.fail(now);
            }
            // A superseded start may still return a handle for this same display.
            // Its channel is closed, and the worker drops it before our next start.
            if self
                .worker
                .as_ref()
                .is_none_or(|worker| worker.is_finished())
            {
                recovery.due = recovery.fast_until.unwrap_or(now + SLOW_RETRY);
                recovery.ask_from = now + ASK_GAP;
                self.start();
            }
        }
        None
    }

    pub(super) async fn next(&mut self) -> FeedEvent {
        loop {
            let now = Instant::now();
            if let Some(event) = self.advance(now) {
                return event;
            }
            let mut wake = now + POLL;
            if let Some(wait) = &self.recovery {
                if wait.due > now {
                    wake = wake.min(wait.due);
                }
            }
            tokio::select! {
                biased;
                _ = async { drop(self.interrupted.acquire().await); }, if self.changes.is_some() => continue,
                _ = tokio::time::sleep_until(wake.into()) => continue,
                result = async { self.opening.as_mut().unwrap().await }, if self.opening.is_some() => {
                    self.opening = None;
                    if self.state != self.current_state() || self.interrupted.is_closed() {
                        continue;
                    }
                    match result {
                        Ok(Ok((index, events))) => {
                            if self.index.is_some_and(|expected| expected != index) {
                                self.retire_index();
                                continue;
                            }
                            self.index = Some(index);
                            self.events = Some(events);
                            if let Some(wait) = &mut self.recovery {
                                wait.started(Instant::now());
                            }
                        }
                        Ok(Err(message)) => {
                            self.stop();
                            self.recovery = None;
                            self.tell_at = None;
                            self.overdue = false;
                            return FeedEvent::Lost(message);
                        }
                        _ => self.interrupted.close(),
                    }
                }
                event = async { self.events.as_mut().unwrap().recv().await }, if self.events.is_some() => {
                    if self.state != self.current_state() || self.interrupted.is_closed() {
                        continue;
                    }
                    match event {
                        Some(CaptureEvent::Frame(frame)) => {
                            if self.events.as_ref().is_some_and(mpsc::Receiver::is_closed)
                                || self.recovery.as_ref().is_some_and(|wait| Instant::now() >= wait.due)
                            {
                                self.interrupted.close();
                                continue;
                            }
                            if frame.display_id == self.target.display_id {
                                self.recovery = None;
                                self.tell_at = None;
                                self.overdue = false;
                                return FeedEvent::Frame(frame);
                            }
                        }
                        Some(CaptureEvent::CursorState(cursor)) => return FeedEvent::CursorState(cursor),
                        _ => self.interrupted.close(),
                    }
                }
            }
        }
    }
}

impl Drop for Checked {
    fn drop(&mut self) {
        self.stop();
    }
}
