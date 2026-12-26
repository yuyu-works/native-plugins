//! Decides what to do about a screen saver that keeps Windows from capturing the desktop.
//!
//! Only a controlling viewer closes a screen saver, and only one that asks for no sign-in. Other
//! viewers are told why there is no picture, until capture works again.

use rd_protocol::NoticeCode;
use std::time::{Duration, Instant};

const CLOSE_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const MAX_CLOSE_ATTEMPTS: u32 = 3;

/// The screen saver as the OS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ScreenSaverState {
    NotRunning,
    /// Running, and closing it shows the desktop without a sign-in.
    Unprotected,
    /// Running over a locked session, or asks for a sign-in when it ends.
    Protected,
    /// Running, but whether it is protected could not be read.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenSaverAction {
    None,
    Close,
    Notify(NoticeCode),
}

/// Follows one viewer through the runs of the screen saver.
#[derive(Debug, Default)]
pub struct ScreenSaverGuard {
    shown: Option<NoticeCode>,
    attempts: u32,
    last_attempt: Option<Instant>,
}

impl ScreenSaverGuard {
    /// Called while the desktop cannot be captured.
    pub fn on_capture_blocked(
        &mut self,
        state: ScreenSaverState,
        controls: bool,
        now: Instant,
    ) -> ScreenSaverAction {
        if state != ScreenSaverState::Unprotected || !controls {
            self.attempts = 0;
            self.last_attempt = None;
        }
        match state {
            ScreenSaverState::NotRunning => self.clear(),
            ScreenSaverState::Protected => self.show(NoticeCode::ScreenSaverProtected),
            ScreenSaverState::Unknown => self.show(NoticeCode::ScreenSaverActive),
            ScreenSaverState::Unprotected if !controls => {
                self.show(NoticeCode::ScreenSaverViewOnly)
            }
            ScreenSaverState::Unprotected => {
                let waiting = self
                    .last_attempt
                    .is_some_and(|at| now.duration_since(at) < CLOSE_RETRY_INTERVAL);
                if waiting {
                    ScreenSaverAction::None
                } else if self.attempts < MAX_CLOSE_ATTEMPTS {
                    self.attempts += 1;
                    self.last_attempt = Some(now);
                    ScreenSaverAction::Close
                } else {
                    self.show(NoticeCode::ScreenSaverActive)
                }
            }
        }
    }

    /// Whether the viewer was told of a screen saver, and not yet that it is gone.
    pub fn is_told(&self) -> bool {
        self.shown.is_some()
    }

    /// Called when a picture of the desktop was captured.
    pub fn on_captured(&mut self) -> ScreenSaverAction {
        self.attempts = 0;
        self.last_attempt = None;
        self.clear()
    }

    fn show(&mut self, code: NoticeCode) -> ScreenSaverAction {
        if self.shown == Some(code) {
            return ScreenSaverAction::None;
        }
        self.shown = Some(code);
        ScreenSaverAction::Notify(code)
    }

    fn clear(&mut self) -> ScreenSaverAction {
        match self.shown.take() {
            Some(_) => ScreenSaverAction::Notify(NoticeCode::ScreenSaverCleared),
            None => ScreenSaverAction::None,
        }
    }
}

/// Classifies a running screen saver. `None` is a setting that could not be read.
#[cfg(any(target_os = "windows", test))]
pub fn classify_running(asks_sign_in: Option<bool>, locked: Option<bool>) -> ScreenSaverState {
    match (asks_sign_in, locked) {
        (Some(true), _) | (_, Some(true)) => ScreenSaverState::Protected,
        (Some(false), Some(false)) => ScreenSaverState::Unprotected,
        _ => ScreenSaverState::Unknown,
    }
}

/// The desktop a window was found on.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaverDesktop {
    /// The user's own desktop, shared with every other app.
    Default,
    /// The desktop Windows keeps for screen savers.
    ScreenSaver,
}

/// Whether a desktop is the one for screen savers. Its name is spelled `Screen-saver` on Windows
/// and `ScreenSaver` in Microsoft's documentation.
#[cfg(any(target_os = "windows", test))]
pub fn is_saver_desktop(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "screen-saver" | "screensaver")
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone)]
pub struct SaverWindow<Id> {
    pub id: Id,
    /// Full path of the program that owns the window.
    pub program: String,
    pub class_name: String,
    pub visible: bool,
    pub fills_monitor: bool,
}

/// Picks the windows that belong to the running screen saver, a `.scr` program. On the user's
/// desktop its settings dialog and preview are `.scr` windows too, so one has to fill a monitor.
#[cfg(any(target_os = "windows", test))]
pub fn pick_saver_windows<Id: Copy>(desktop: SaverDesktop, windows: &[SaverWindow<Id>]) -> Vec<Id> {
    let own: Vec<&SaverWindow<Id>> = windows
        .iter()
        .filter(|w| w.program.to_ascii_lowercase().ends_with(".scr"))
        .collect();
    let ids = |keep: &dyn Fn(&SaverWindow<Id>) -> bool| -> Vec<Id> {
        own.iter().filter(|w| keep(w)).map(|w| w.id).collect()
    };
    if desktop == SaverDesktop::Default {
        return ids(&|w| w.visible && w.fills_monitor);
    }
    let visible = ids(&|w| w.visible);
    if !visible.is_empty() {
        return visible;
    }
    // A saver can leave the drawing to a child process and keep its own window hidden. The input
    // method's helper windows belong to the system and are never closed.
    ids(&|w| !matches!(w.class_name.as_str(), "IME" | "MSCTFIME UI"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn a_controlling_viewer_closes_the_saver_and_is_told_when_that_fails() {
        let start = Instant::now();
        let mut guard = ScreenSaverGuard::default();
        let mut blocked =
            |secs| guard.on_capture_blocked(ScreenSaverState::Unprotected, true, at(start, secs));
        assert_eq!(blocked(0), ScreenSaverAction::Close);
        assert_eq!(blocked(1), ScreenSaverAction::None);
        assert_eq!(blocked(2), ScreenSaverAction::Close);
        assert_eq!(blocked(4), ScreenSaverAction::Close);
        assert_eq!(blocked(5), ScreenSaverAction::None);
        assert_eq!(blocked(6), ScreenSaverAction::Notify(NoticeCode::ScreenSaverActive));
        assert_eq!(blocked(60), ScreenSaverAction::None);

        assert_eq!(
            guard.on_captured(),
            ScreenSaverAction::Notify(NoticeCode::ScreenSaverCleared)
        );
        assert_eq!(guard.on_captured(), ScreenSaverAction::None);
        // The next run starts over.
        assert_eq!(
            guard.on_capture_blocked(ScreenSaverState::Unprotected, true, at(start, 61)),
            ScreenSaverAction::Close
        );
        // Closed in time: the viewer never sees a notice.
        assert_eq!(guard.on_captured(), ScreenSaverAction::None);
    }

    #[test]
    fn never_closes_for_a_view_only_viewer_or_a_protected_or_unknown_saver() {
        let start = Instant::now();
        for (state, controls, code) in [
            (ScreenSaverState::Unprotected, false, NoticeCode::ScreenSaverViewOnly),
            (ScreenSaverState::Protected, true, NoticeCode::ScreenSaverProtected),
            (ScreenSaverState::Protected, false, NoticeCode::ScreenSaverProtected),
            (ScreenSaverState::Unknown, true, NoticeCode::ScreenSaverActive),
        ] {
            let mut guard = ScreenSaverGuard::default();
            assert_eq!(
                guard.on_capture_blocked(state, controls, start),
                ScreenSaverAction::Notify(code)
            );
            for secs in 1..20 {
                assert_eq!(
                    guard.on_capture_blocked(state, controls, at(start, secs)),
                    ScreenSaverAction::None
                );
            }
        }

        let mut guard = ScreenSaverGuard::default();
        assert_eq!(
            guard.on_capture_blocked(ScreenSaverState::NotRunning, true, start),
            ScreenSaverAction::None
        );
    }

    #[test]
    fn taking_control_closes_the_saver_and_a_lock_stops_it() {
        let start = Instant::now();
        let mut guard = ScreenSaverGuard::default();
        guard.on_capture_blocked(ScreenSaverState::Unprotected, false, start);
        assert_eq!(
            guard.on_capture_blocked(ScreenSaverState::Unprotected, true, start),
            ScreenSaverAction::Close
        );
        assert_eq!(
            guard.on_capture_blocked(ScreenSaverState::Protected, true, at(start, 3)),
            ScreenSaverAction::Notify(NoticeCode::ScreenSaverProtected)
        );
        assert_eq!(
            guard.on_capture_blocked(ScreenSaverState::NotRunning, true, at(start, 4)),
            ScreenSaverAction::Notify(NoticeCode::ScreenSaverCleared)
        );
    }

    #[test]
    fn only_a_saver_read_as_unprotected_and_unlocked_may_be_closed() {
        assert_eq!(classify_running(Some(false), Some(false)), ScreenSaverState::Unprotected);
        assert_eq!(classify_running(Some(true), Some(false)), ScreenSaverState::Protected);
        assert_eq!(classify_running(Some(false), Some(true)), ScreenSaverState::Protected);
        assert_eq!(classify_running(None, Some(true)), ScreenSaverState::Protected);
        assert_eq!(classify_running(Some(false), None), ScreenSaverState::Unknown);
        assert_eq!(classify_running(None, Some(false)), ScreenSaverState::Unknown);
    }

    #[test]
    fn picks_only_the_savers_own_windows() {
        let window = |id: u32, program: &str, class: &str, visible, fills_monitor| SaverWindow {
            id,
            program: program.into(),
            class_name: class.into(),
            visible,
            fills_monitor,
        };
        let windows = [
            window(1, r"C:\Windows\System32\Bubbles.SCR", "D3DSaverWndClass", true, true),
            window(2, r"C:\Windows\explorer.exe", "Progman", true, true),
            window(3, r"C:\Windows\System32\ssText3d.scr", "#32770", true, false),
            window(4, r"C:\Windows\System32\Bubbles.scr", "IME", false, false),
        ];
        assert_eq!(pick_saver_windows(SaverDesktop::Default, &windows), vec![1]);
        assert_eq!(pick_saver_windows(SaverDesktop::ScreenSaver, &windows), vec![1, 3]);

        assert!(is_saver_desktop("Screen-saver"));
        assert!(!is_saver_desktop("Winlogon") && !is_saver_desktop("Default"));

        let hidden = [
            window(5, r"C:\apps\wallpaper.scr", "Host", false, false),
            window(6, r"C:\apps\wallpaper.scr", "MSCTFIME UI", false, false),
            window(7, r"C:\apps\render.exe", "Render", true, true),
        ];
        assert_eq!(pick_saver_windows(SaverDesktop::Default, &hidden), Vec::<u32>::new());
        assert_eq!(pick_saver_windows(SaverDesktop::ScreenSaver, &hidden), vec![5]);
    }
}
