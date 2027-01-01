//! The pictures of the one display a viewer looks at.
//!
//! A capture belongs to one display for as long as it lives. Another display gets a capture of its
//! own, and nothing the earlier one still delivers can reach the viewer. Capture starts on a thread
//! of its own, because the OS can take seconds over it. Backends with a console and power monitor
//! also check the source before starting a capture and throughout recovery.

use crate::cursor::CursorState;
use crate::platform::{CaptureEvent, CaptureStream, CapturedFrame, PlatformBackend};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Semaphore};

mod checked;

/// How long a display may take to give its first picture.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
/// How soon a capture that did not start, or ended at once, is tried again.
const RESTART_DELAY: Duration = Duration::from_millis(300);
/// The two times above double with each attempt, up to 2^3 times as long.
const MAX_BACKOFF_SHIFT: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureTarget {
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub local_cursor: bool,
    pub cursor_images: bool,
}

#[derive(Debug)]
pub enum FeedEvent {
    /// Revoke the current picture and input before accepting a fresh capture.
    Paused(&'static str),
    /// A picture of the display that was asked for last.
    Frame(Arc<CapturedFrame>),
    CursorState(CursorState),
    /// The desktop cannot be captured for now. The capture itself goes on trying.
    Blocked,
    /// There is no capture: the permission is missing, no display is on, or the OS ended it.
    Lost(String),
    /// The display gave no picture in time. Comes once for each display asked for.
    Waiting,
}

type Started = (Box<dyn CaptureStream>, mpsc::Receiver<CaptureEvent>);

struct StartError {
    message: String,
    permitted: bool,
    has_displays: bool,
}

struct Setup {
    target: CaptureTarget,
    done: oneshot::Receiver<Result<Started, StartError>>,
}

/// Kept until the display has given its first picture.
struct Wait {
    tell_at: Option<Instant>,
    retry_at: Option<Instant>,
    attempts: u32,
    blocked_at: Option<Instant>,
    lost_told: bool,
}

impl Wait {
    fn new(now: Instant) -> Self {
        Self {
            tell_at: Some(now + FIRST_FRAME_TIMEOUT),
            retry_at: None,
            attempts: 0,
            blocked_at: None,
            lost_told: false,
        }
    }

    fn backoff(&self, base: Duration) -> Duration {
        base * (1 << self.attempts.min(MAX_BACKOFF_SHIFT))
    }
}

enum Step {
    Started(Result<Started, StartError>),
    Captured(Option<CaptureEvent>),
    Due,
}

pub struct CaptureFeed {
    backend: Arc<dyn PlatformBackend>,
    target: CaptureTarget,
    /// None while `setup` is there: a setup takes the earlier capture along to end it first.
    stream: Option<Box<dyn CaptureStream>>,
    events: Option<mpsc::Receiver<CaptureEvent>>,
    setup: Option<Setup>,
    wait: Option<Wait>,
    checked: Option<checked::Checked>,
}

impl CaptureFeed {
    pub fn new(backend: Arc<dyn PlatformBackend>, target: CaptureTarget) -> Self {
        let checked = backend
            .capture_state(target.display_id)
            .map(|state| checked::Checked::new(backend.clone(), target, state));
        let mut feed = Self {
            backend,
            target,
            stream: None,
            events: None,
            setup: None,
            wait: None,
            checked,
        };
        if feed.checked.is_none() {
            feed.wait = Some(Wait::new(Instant::now()));
            feed.set_up();
        }
        feed
    }

    pub fn state(&self) -> Option<u64> {
        self.checked.as_ref().map(|capture| capture.state)
    }

    pub fn interrupted(&self) -> Arc<Semaphore> {
        self.checked
            .as_ref()
            .map(|capture| capture.interrupted.clone())
            .unwrap_or_else(|| Arc::new(Semaphore::new(0)))
    }

    pub fn is_current(&self) -> bool {
        self.checked
            .as_ref()
            .is_none_or(checked::Checked::is_current)
    }

    pub fn picture_index(&self, polled: u8) -> u8 {
        self.checked.as_ref().and_then(|c| c.index).unwrap_or(polled)
    }

    pub fn renumber(&mut self, index: u8) {
        if let Some(capture) = &mut self.checked {
            capture.renumber(index);
        }
    }

    pub fn retry(&mut self) {
        if let Some(capture) = &mut self.checked {
            capture.retry();
        }
    }

    pub fn target(&self) -> CaptureTarget {
        self.target
    }

    /// The current target emitted Waiting and has not produced a picture or reported Lost.
    pub fn first_frame_overdue(&self) -> bool {
        if let Some(capture) = &self.checked {
            return capture.overdue;
        }
        self.wait
            .as_ref()
            .is_some_and(|wait| wait.tell_at.is_none() && !wait.lost_told)
    }

    /// Asks for `target`. Returns whether that is another display, whose first picture is to come.
    pub fn set_target(&mut self, target: CaptureTarget) -> bool {
        let switched = target.display_id != self.target.display_id;
        self.target = target;
        if let Some(capture) = &mut self.checked {
            capture.set_target(target);
        } else if switched {
            self.wait = Some(Wait::new(Instant::now()));
            self.events = None;
            // One that is under way is for an earlier display, and is replaced when it is done.
            if self.setup.is_none() {
                self.set_up();
            }
        } else if let Some(stream) = self.stream.as_mut() {
            reconfigure(stream.as_mut(), target);
        }
        switched
    }

    /// The next event. Losing the returned future loses nothing.
    pub async fn next(&mut self) -> FeedEvent {
        if let Some(capture) = &mut self.checked {
            return capture.next().await;
        }
        loop {
            let deadline = self
                .wait
                .as_ref()
                .and_then(|w| w.tell_at.into_iter().chain(w.retry_at).min());
            let setup = &mut self.setup;
            let events = &mut self.events;
            let step = tokio::select! {
                biased;
                done = async {
                    match setup.as_mut() {
                        Some(setup) => (&mut setup.done).await,
                        None => std::future::pending().await,
                    }
                } => Step::Started(done.unwrap_or_else(|_| {
                    Err(StartError {
                        message: "The screen capture could not be started".into(),
                        permitted: true,
                        has_displays: true,
                    })
                })),
                event = async {
                    match events.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending().await,
                    }
                } => Step::Captured(event),
                _ = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending().await,
                    }
                } => Step::Due,
            };
            let event = match step {
                Step::Started(result) => self.on_started(result),
                Step::Captured(event) => self.on_captured(event),
                Step::Due => self.on_due(Instant::now()),
            };
            if let Some(event) = event {
                return event;
            }
        }
    }

    fn set_up(&mut self) {
        let earlier = self.stream.take();
        self.events = None;
        let (tx, done) = oneshot::channel();
        let backend = Arc::clone(&self.backend);
        let target = self.target;
        // Not a Tokio blocking task: those hold up the end of the program until they return.
        let _ = std::thread::Builder::new()
            .name("yuyu-rd-capture".into())
            .spawn(move || {
                drop(earlier);
                let result = backend
                    .start_capture(
                        target.display_id,
                        target.width,
                        target.height,
                        target.fps,
                        target.local_cursor,
                        target.cursor_images,
                    )
                    .map_err(|message| StartError {
                        message,
                        permitted: backend.probe_permissions().screen_recording,
                        has_displays: !backend.list_displays().is_empty(),
                    });
                let _ = tx.send(result);
            });
        self.setup = Some(Setup { target, done });
    }

    fn on_started(&mut self, result: Result<Started, StartError>) -> Option<FeedEvent> {
        let setup = self.setup.take()?;
        if setup.target.display_id != self.target.display_id {
            self.stream = result.ok().map(|(stream, _)| stream);
            self.set_up();
            return None;
        }
        let now = Instant::now();
        match result {
            Ok((mut stream, events)) => {
                if setup.target != self.target {
                    reconfigure(stream.as_mut(), self.target);
                }
                self.stream = Some(stream);
                self.events = Some(events);
                if let Some(wait) = self.wait.as_mut() {
                    wait.retry_at = Some(now + wait.backoff(FIRST_FRAME_TIMEOUT));
                }
                None
            }
            Err(err) if !err.permitted => {
                self.wait = None;
                Some(FeedEvent::Lost(err.message))
            }
            Err(err) => {
                let wait = self.wait.as_mut()?;
                wait.retry_at = Some(now + wait.backoff(RESTART_DELAY));
                if err.has_displays || wait.lost_told {
                    return None;
                }
                // No display is on at all, which the host words better than a wait for this one.
                wait.lost_told = true;
                wait.tell_at = None;
                Some(FeedEvent::Lost(err.message))
            }
        }
    }

    fn on_captured(&mut self, event: Option<CaptureEvent>) -> Option<FeedEvent> {
        match event {
            Some(CaptureEvent::Frame(frame)) => {
                if frame.display_id != self.target.display_id {
                    return None;
                }
                self.wait = None;
                Some(FeedEvent::Frame(frame))
            }
            Some(CaptureEvent::CursorState(cursor)) => Some(FeedEvent::CursorState(cursor)),
            Some(CaptureEvent::Blocked) => {
                if let Some(wait) = self.wait.as_mut() {
                    wait.blocked_at = Some(Instant::now());
                }
                Some(FeedEvent::Blocked)
            }
            Some(CaptureEvent::PermissionLost(message)) => {
                self.events = None;
                if let Some(wait) = self.wait.as_mut() {
                    // The next setup finds out whether the permission is really gone.
                    wait.retry_at = Some(Instant::now() + wait.backoff(RESTART_DELAY));
                    return None;
                }
                self.stream = None;
                Some(FeedEvent::Lost(message))
            }
            None => {
                self.events = None;
                None
            }
        }
    }

    fn on_due(&mut self, now: Instant) -> Option<FeedEvent> {
        let wait = self.wait.as_mut()?;
        if wait.retry_at.is_some_and(|at| now >= at) {
            // A blocked capture is alive and tries by itself.
            let blocked = wait
                .blocked_at
                .is_some_and(|at| now.duration_since(at) < 2 * FIRST_FRAME_TIMEOUT);
            if blocked {
                wait.retry_at = Some(now + FIRST_FRAME_TIMEOUT);
            } else {
                wait.retry_at = None;
                wait.attempts += 1;
                if wait.attempts <= MAX_BACKOFF_SHIFT {
                    eprintln!(
                        "[yuyu-remote-desktop] no picture of display {} yet; setting its capture up again",
                        self.target.display_id
                    );
                }
                self.set_up();
            }
        }
        let wait = self.wait.as_mut()?;
        if wait.tell_at.is_some_and(|at| now >= at) {
            wait.tell_at = None;
            return Some(FeedEvent::Waiting);
        }
        None
    }
}

fn reconfigure(stream: &mut dyn CaptureStream, target: CaptureTarget) {
    if let Err(err) =
        stream.reconfigure(target.width, target.height, target.fps, target.local_cursor)
    {
        eprintln!("[yuyu-remote-desktop] capture reconfigure failed: {err}");
    }
}
