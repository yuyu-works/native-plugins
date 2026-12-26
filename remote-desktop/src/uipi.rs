//! Tracks whether a viewer was told that Windows UIPI blocks its input, so the viewer gets one
//! `uipi_cleared` notice once an ordinary window is confirmed to be in the foreground again.

use std::time::{Duration, Instant};

/// Whether the foreground window accepts injected input from this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ForegroundAccess {
    /// The foreground process was read and runs without elevation.
    Allowed,
    /// The foreground process is elevated, or refuses to be read.
    Blocked,
    /// There is no foreground window, or its process could not be checked.
    Unknown,
}

/// Classifies the foreground process. `elevated` is `None` when its token could not be read.
#[cfg(any(target_os = "windows", test))]
pub fn classify_foreground(
    self_elevated: bool,
    open_denied: bool,
    elevated: Option<bool>,
) -> ForegroundAccess {
    match (self_elevated, open_denied, elevated) {
        (true, _, _) => ForegroundAccess::Allowed,
        (_, true, _) | (_, _, Some(true)) => ForegroundAccess::Blocked,
        (_, _, Some(false)) => ForegroundAccess::Allowed,
        (_, _, None) => ForegroundAccess::Unknown,
    }
}

#[derive(Debug, Default)]
pub struct UipiNoticeTracker {
    blocked: bool,
    last_sent: Option<Instant>,
}

impl UipiNoticeTracker {
    /// Records rejected input. Returns whether to send `uipi_blocked` now.
    pub fn on_blocked(&mut self, now: Instant, repeat_after: Duration) -> bool {
        self.blocked = true;
        let due = self
            .last_sent
            .map_or(true, |sent| now.duration_since(sent) >= repeat_after);
        if due {
            self.last_sent = Some(now);
        }
        due
    }

    /// Whether the foreground window needs checking for the end of the restriction.
    pub fn is_blocked(&self) -> bool {
        self.blocked
    }

    /// Whether `access` ends the restriction the viewer was told about.
    pub fn ends_with(&self, access: ForegroundAccess) -> bool {
        self.blocked && access == ForegroundAccess::Allowed
    }

    /// Records that `uipi_cleared` was sent. The next rejection is reported at once.
    pub fn on_cleared_sent(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_protocol::{NoticeCode, PluginControlMessage};

    const REPEAT: Duration = Duration::from_secs(3);

    #[test]
    fn clears_once_and_only_after_an_ordinary_window_is_confirmed() {
        let start = Instant::now();
        let mut tracker = UipiNoticeTracker::default();
        assert!(!tracker.ends_with(ForegroundAccess::Allowed));

        assert!(tracker.on_blocked(start, REPEAT));
        assert!(!tracker.on_blocked(start + Duration::from_secs(1), REPEAT));
        assert!(tracker.on_blocked(start + Duration::from_secs(4), REPEAT));

        assert!(!tracker.ends_with(ForegroundAccess::Blocked));
        assert!(!tracker.ends_with(ForegroundAccess::Unknown));
        assert!(tracker.ends_with(ForegroundAccess::Allowed));
        // A notice that could not be queued is tried again.
        assert!(tracker.ends_with(ForegroundAccess::Allowed));
        tracker.on_cleared_sent();
        assert!(!tracker.ends_with(ForegroundAccess::Allowed));

        // A new restriction is reported at once, inside the repeat interval of the last one.
        assert!(tracker.on_blocked(start + Duration::from_secs(5), REPEAT));
        assert!(tracker.is_blocked());
    }

    #[test]
    fn unreadable_foreground_processes_never_count_as_ordinary() {
        assert_eq!(classify_foreground(false, false, Some(false)), ForegroundAccess::Allowed);
        assert_eq!(classify_foreground(false, false, Some(true)), ForegroundAccess::Blocked);
        assert_eq!(classify_foreground(false, true, None), ForegroundAccess::Blocked);
        assert_eq!(classify_foreground(false, false, None), ForegroundAccess::Unknown);
        assert_eq!(classify_foreground(true, true, None), ForegroundAccess::Allowed);
    }

    #[test]
    fn cleared_notice_keeps_the_shape_older_hosts_read() {
        let notice = PluginControlMessage::Notice {
            code: NoticeCode::UipiCleared,
            message: String::new(),
        };
        assert_eq!(
            serde_json::to_value(&notice).unwrap(),
            serde_json::json!({ "type": "notice", "code": "uipi_cleared", "message": "" })
        );
    }
}
