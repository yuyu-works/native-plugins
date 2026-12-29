//! Per-viewer display state waiting for control stream capacity. Each kind
//! has one slot. A newer state replaces the old one while output is full.
use super::*;

#[derive(Default)]
pub(super) struct DisplayUpdates {
    list: Option<PluginControlMessage>,
    lists_queued: u64,
    saver: Option<NoticeCode>,
    lost: Option<String>,
    waiting_sent: bool,
    waiting_wanted: bool,
}

impl DisplayUpdates {
    pub(super) fn changed(&mut self, pipeline: &ViewerPipeline, switched: bool) {
        if switched {
            self.lost = None;
        }
        self.list = Some(PluginControlMessage::DisplaysChanged {
            displays: pipeline.displays.clone(),
            active_display_index: pipeline.active_display_index,
        });
    }

    pub(super) fn announced(&self, written: u64) -> bool {
        // SessionReady precedes every DisplaysChanged on this viewer's FIFO.
        self.list.is_none() && written == self.lists_queued + 1
    }

    pub(super) fn saver(&mut self, code: NoticeCode) {
        self.saver = Some(code);
    }

    pub(super) fn lost(&mut self, message: String) {
        self.lost = Some(message);
    }

    pub(super) fn check_wait(&mut self, overdue: bool) {
        // Cancel an unsent wait when hidden, lost or superseded. An already
        // delivered wait is cleared only by a picture, even across switches.
        if overdue || !self.waiting_sent {
            self.waiting_wanted = overdue;
        }
    }

    pub(super) fn captured(&mut self) {
        self.lost = None;
        self.waiting_wanted = false;
    }

    pub(super) fn pending(&self) -> bool {
        self.list.is_some()
            || self.saver.is_some()
            || self.lost.is_some()
            || self.waiting_sent != self.waiting_wanted
    }

    pub(super) fn send(&mut self, slot: mpsc::Permit<'_, PluginControlMessage>) {
        use NoticeCode::*;
        if let Some(code) = self.saver.take() {
            // The saver replaces the wait on the viewer. Re-evaluate the
            // current display when it clears, even if we already sent a wait.
            if code != ScreenSaverCleared {
                self.waiting_sent = false;
                self.waiting_wanted = false;
            }
            let message = match code {
                ScreenSaverViewOnly => {
                    "A screen saver is running. A view-only connection does not close it."
                }
                ScreenSaverProtected => {
                    "A screen saver is running and asks for a sign-in on the computer."
                }
                ScreenSaverActive => "A screen saver is running and could not be closed.",
                _ => "",
            };
            slot.send(PluginControlMessage::Notice {
                code,
                message: message.into(),
            });
        } else if let Some(message) = self.lost.take() {
            slot.send(PluginControlMessage::Notice {
                code: PermissionLost,
                message,
            });
        } else if self.waiting_sent != self.waiting_wanted {
            let (code, message) = if self.waiting_wanted {
                // Older clients may keep showing the text after recovery.
                (
                    DisplayWaiting,
                    "This display gave no picture at first, so its capture is set up again.",
                )
            } else {
                (DisplayReady, "")
            };
            slot.send(PluginControlMessage::Notice {
                code,
                message: message.into(),
            });
            self.waiting_sent = self.waiting_wanted;
        } else if let Some(list) = self.list.take() {
            self.lists_queued += 1;
            slot.send(list);
        }
    }
}
