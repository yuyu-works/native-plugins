//! Boundaries shared by the input thread, video encoder and control writer.
use super::*;
use tokio::sync::{watch, Semaphore};

pub(super) type CaptureGuard = (u64, Arc<Semaphore>);

impl InputRoutingState {
    pub(super) fn capture_current(&self, backend: &dyn PlatformBackend, id: u32) -> bool {
        self.capture.as_ref().is_none_or(|(source, interrupted)| {
            !interrupted.is_closed() && backend.capture_state(id) == Some(*source)
        })
    }
}

#[derive(Default)]
pub(super) struct CaptureNotices {
    pub(super) resuming: bool,
    pub(super) written: Option<watch::Receiver<()>>,
}

impl ViewerPipeline {
    pub(super) fn invalidate_picture(&mut self) {
        self.pending_frame = None;
        self.last_frame = None;
        self.last_sent_avcc = None;
        self.tail_timer_deadline = None;
        self.static_refine_deadline = None;
        self.last_submission = None;
        self.refined_since_last_motion = false;
        self.shown_since = Instant::now();
        self.next_due = self.shown_since;
        self.dirty.reset();
        self.abr.restart_picture();
        self.capture.resuming = true;
        self.display_stage = match self.display_stage {
            DisplayStage::AwaitingNotice { .. } => DisplayStage::AwaitingNotice { replay: false },
            _ => DisplayStage::AwaitingPicture,
        };
    }

    // One producer waits for the FIFO writer after each transition. This keeps a later
    // picture behind the pause, even when control and video have separate credit.
    pub(super) async fn capture_notice(&mut self, notice: PluginControlMessage) -> bool {
        if self.ctrl_out_tx.send(notice).await.is_err() {
            return false;
        }
        match &mut self.capture.written {
            Some(written) => written.changed().await.is_ok(),
            None => true,
        }
    }

    pub(super) async fn send_picture(
        &mut self,
        packet: bytes::Bytes,
    ) -> Result<(), StreamSendError> {
        let feed = &mut self.feed;
        self.bus
            .send_frame_while(
                self.video_stream_id,
                packet,
                VIDEO_CREDIT_TIMEOUT,
                move || feed.is_current(),
            )
            .await
    }
}
