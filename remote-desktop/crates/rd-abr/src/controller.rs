//! Adaptive bitrate, queueing-delay congestion control, byte-level bandwidth estimation (BWE),
//! and IDR recovery controller.
//!
//! Key invariants:
//! - Pre-encode drops (pacing / in-flight budget) NEVER force an IDR keyframe because the encoder
//!   reference chain remains intact.
//! - IDR keyframes are ONLY generated for: session start/unpause, display/resolution reconfigure,
//!   explicit viewer `requestKeyframe`, or an actual post-encode drop.
//! - Queueing delay is relative to the baseline RTT. Once warmed up, a lone slow acknowledgment
//!   holds the current rate while the next sample confirms or clears the spike.
//! - Slow viewer decoding (`decodeMs`) only adjusts target resolution cap and NEVER collapses bitrate.

use crate::preset::{preset_profile_for, QualityProfile};
use rd_protocol::{IdrReasonCounts, QualityPreset, TransportHint};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Unacknowledged media frames allowed at any time, which is all a short link needs.
/// Primary pacing is enforced via the byte-level in-flight budget (`BWE * (min_rtt + 40 ms)`).
pub const MIN_IN_FLIGHT_FRAMES: usize = 4;

/// Most media frames that may be unacknowledged at once, however long the round trip is.
pub const MAX_IN_FLIGHT_FRAMES: usize = 32;

/// Target queue allowance added to `min_rtt` when computing the byte-level in-flight window.
pub const TARGET_QUEUE_MS: f64 = 40.0;

/// Queueing delay (`rtt - min_rtt_10s`) threshold that signals network congestion.
pub const QUEUE_DELAY_CONGESTION_MS: f64 = 60.0;

/// Rolling window duration used to track baseline `min_rtt_ms`.
pub const MIN_RTT_WINDOW: Duration = Duration::from_secs(10);

/// Safe lower bound on the in-flight byte budget so small packets and IDRs never deadlock.
pub const MIN_IN_FLIGHT_BUDGET_BYTES: u32 = 64 * 1024;

/// Fraction of estimated bandwidth allocated to the encoder target bitrate.
pub const TARGET_BWE_UTILIZATION: f64 = 0.85;

/// Maximum relative bitrate adjustment allowed per ABR update step (±15%).
pub const MAX_BITRATE_RAMP_FRACTION: f64 = 0.15;

const DECODE_OVERLOAD_MS: f64 = 28.0;
const DECODE_RECOVER_MS: f64 = 14.0;
const DECODE_STEP_DOWN_STREAK: u32 = 6;
const DECODE_STEP_UP_STREAK: u32 = 45;
const DECODE_STEP_DOWN_COOLDOWN: Duration = Duration::from_secs(2);
const DECODE_STEP_UP_COOLDOWN: Duration = Duration::from_secs(5);
const CONGESTION_STEP_COOLDOWN: Duration = Duration::from_millis(300);
const RECOVERY_STEP_COOLDOWN: Duration = Duration::from_millis(800);
const RECOVERY_HEALTHY_STREAK: u32 = 10;
const MAX_ACTIVE_SEND_GAP: Duration = Duration::from_millis(250);
const KEYFRAME_RATE_WINDOW: Duration = Duration::from_secs(60);
/// Latest round trips checked for a standing queue.
const STANDING_QUEUE_SAMPLES: usize = 12;
/// Keep the startup response until we have matched this many ACKs to sent frames.
const QUEUE_WARMUP_ACKS: u32 = 8;

/// Resolution ladder (vertical height in pixels) used when slow decoding steps down resolution.
const RESOLUTION_LADDER: &[u32] = &[2160, 1440, 1080, 720, 540];

/// Reason why a forced IDR keyframe was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdrReason {
    Initial,
    Reconfigure,
    ViewerRequest,
    PostEncodeDrop,
}

/// Viewer acknowledgment sample processed by `AbrController::on_ack_sample`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AckSample {
    pub seq: u32,
    pub decode_ms: Option<f64>,
    pub recv_at_us: Option<u64>,
    pub bytes: Option<u32>,
}

/// Decision produced by `AbrController::on_dirty_frame` for each candidate frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDecision {
    /// Drop this frame before encoding (paused, or in-flight frame/byte budget reached).
    /// Pre-encode drops NEVER force an IDR keyframe.
    Drop,
    /// Encode and emit the frame.
    Encode {
        /// Force an IDR keyframe (only for initial/unpause, reconfigure, viewer request, or post-encode drop).
        force_keyframe: bool,
        /// Re-emit `H264_CONFIG` (`avcC`) before the keyframe.
        emit_config: bool,
        /// Current target bitrate in bps.
        bitrate_bps: u32,
        /// Current baseline JPEG quality (1..=100).
        jpeg_quality: u8,
        /// Cause of `force_keyframe` when true.
        idr_reason: Option<IdrReason>,
    },
}

/// Diagnostic snapshot of ABR state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbrStats {
    pub preset: QualityPreset,
    pub target_bitrate_bps: u32,
    pub estimated_bandwidth_bps: u32,
    pub target_fps: u32,
    pub recommended_max_height: Option<u32>,
    pub in_flight: usize,
    pub in_flight_bytes: u32,
    pub in_flight_byte_budget: u32,
    pub dropped_frames: u64,
    pub sent_frames: u64,
    pub ewma_decode_ms: f64,
    pub ewma_rtt_ms: f64,
    pub min_rtt_ms: f64,
    pub queue_delay_ms: f64,
    pub keyframes_last_minute: u32,
    pub idr_reasons: IdrReasonCounts,
}

#[derive(Debug, Clone, Copy)]
struct InFlightEntry {
    seq: u32,
    sent_at: Instant,
    bytes: u32,
}

#[derive(Debug, Clone, Copy)]
struct DeliverySample {
    sent_at: Instant,
    acked_at: Instant,
    recv_at_us: Option<u64>,
    bytes: u32,
}

/// Keep fractional bits across frequent rate changes. Debt has units of bits times
/// nanoseconds, so draining it requires only elapsed nanoseconds times bits/second.
#[derive(Debug, Clone, Copy)]
struct AppRate {
    bitrate_bps: u32,
    fps: u32,
    debt: u128,
    updated: Instant,
}

impl AppRate {
    fn drain(&mut self, now: Instant, bps: u32) {
        let elapsed = now.saturating_duration_since(self.updated).as_nanos();
        self.debt = self.debt.saturating_sub(elapsed * u128::from(bps));
        self.updated = now;
    }

    fn deadline(&self, bps: u32) -> Option<Instant> {
        let bps = u128::from(bps);
        let excess = self.debt.saturating_sub(60_000_000 * bps);
        (excess > 0).then(|| self.updated + Duration::from_nanos(excess.div_ceil(bps) as u64))
    }
}

/// Per-viewer adaptive bitrate, queueing-delay BWE, and IDR recovery state machine.
#[derive(Debug)]
pub struct AbrController {
    profile: QualityProfile,
    transport_hint: Option<TransportHint>,
    paused: bool,
    /// Uncapped request, so switching quality can raise the limits again.
    app_rate: Option<AppRate>,
    sent_at_auto_rate: bool,
    estimated_bwe_bps: f64,
    target_bitrate_bps: u32,
    target_fps: u32,
    jpeg_quality: u8,
    decode_max_height_cap: Option<u32>,
    in_flight: VecDeque<InFlightEntry>,
    in_flight_bytes: u32,
    /// Frame slots opened so far, one more for each healthy acknowledgment.
    opened_frames: usize,
    next_seq: u32,
    last_acked_seq: u32,
    pending_idr_reason: Option<IdrReason>,
    emit_config: bool,
    healthy_acks_streak: u32,
    warmup_acks_left: u32,
    slow_decode_streak: u32,
    fast_decode_streak: u32,
    dropped_frames: u64,
    sent_frames: u64,
    ewma_decode_ms: f64,
    ewma_rtt_ms: f64,
    min_rtt_ms: f64,
    /// Shortest round trip of the session. It never rises, unlike `min_rtt_ms`, so a queue that
    /// outlasts `MIN_RTT_WINDOW` cannot pass for a longer link.
    base_rtt_ms: f64,
    queue_delay_ms: f64,
    rtt_window: VecDeque<(Instant, f64)>,
    recent_queue_delays: VecDeque<f64>,
    delivery_window: VecDeque<DeliverySample>,
    keyframe_timestamps: VecDeque<Instant>,
    idr_reasons: IdrReasonCounts,
    last_bitrate_step_at: Instant,
    last_resolution_step_at: Instant,
}

impl AbrController {
    pub fn new(preset: QualityPreset) -> Self {
        Self::new_with_transport(preset, None)
    }

    pub fn new_with_transport(preset: QualityPreset, transport: Option<TransportHint>) -> Self {
        let profile = preset_profile_for(preset, transport);
        let now = Instant::now();
        let initial_bwe = (profile.initial_bitrate_bps as f64) / TARGET_BWE_UTILIZATION;
        Self {
            profile,
            transport_hint: transport,
            paused: false,
            app_rate: None,
            sent_at_auto_rate: false,
            estimated_bwe_bps: initial_bwe,
            target_bitrate_bps: profile.initial_bitrate_bps,
            target_fps: profile.target_fps,
            jpeg_quality: profile.jpeg_quality,
            decode_max_height_cap: None,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT_FRAMES + 2),
            in_flight_bytes: 0,
            opened_frames: MIN_IN_FLIGHT_FRAMES,
            next_seq: 1,
            last_acked_seq: 0,
            pending_idr_reason: Some(IdrReason::Initial),
            emit_config: true,
            healthy_acks_streak: 0,
            warmup_acks_left: QUEUE_WARMUP_ACKS,
            slow_decode_streak: 0,
            fast_decode_streak: 0,
            dropped_frames: 0,
            sent_frames: 0,
            ewma_decode_ms: 0.0,
            ewma_rtt_ms: 0.0,
            min_rtt_ms: 0.0,
            base_rtt_ms: 0.0,
            queue_delay_ms: 0.0,
            rtt_window: VecDeque::with_capacity(64),
            recent_queue_delays: VecDeque::with_capacity(8),
            delivery_window: VecDeque::with_capacity(16),
            keyframe_timestamps: VecDeque::with_capacity(32),
            idr_reasons: IdrReasonCounts::default(),
            last_bitrate_step_at: now,
            last_resolution_step_at: now,
        }
    }

    pub fn preset(&self) -> QualityPreset {
        self.profile.preset
    }

    pub fn profile(&self) -> QualityProfile {
        self.profile
    }

    pub fn transport_hint(&self) -> Option<TransportHint> {
        self.transport_hint
    }

    pub fn target_bitrate_bps(&self) -> u32 {
        self.app_rate.map_or(self.target_bitrate_bps, |rate| {
            rate.bitrate_bps.clamp(200_000, self.profile.max_bitrate_bps)
        })
    }

    pub fn estimated_bandwidth_bps(&self) -> u32 {
        if self.app_controls_rate() {
            return self.target_bitrate_bps();
        }
        self.estimated_bwe_bps.round().max(0.0) as u32
    }

    pub fn target_fps(&self) -> u32 {
        self.app_rate.map_or(self.target_fps, |rate| rate.fps.min(self.profile.target_fps))
    }

    pub fn app_controls_rate(&self) -> bool {
        self.app_rate.is_some()
    }

    pub fn set_video_rate(&mut self, rate: Option<(u32, u32)>, now: Instant) {
        if self.app_controls_rate() != rate.is_some() {
            if rate.is_none() {
                // The automatic target and estimate stay frozen while the app sets the rate.
                // Without a previous automatic send, start no faster than the last app rate.
                if !self.sent_at_auto_rate {
                    self.target_bitrate_bps = self.target_bitrate_bps().min(self.profile.initial_bitrate_bps);
                    self.estimated_bwe_bps = f64::from(self.target_bitrate_bps) / TARGET_BWE_UTILIZATION;
                }
                self.last_bitrate_step_at = now;
            }
            self.reset_network_samples();
        }
        self.drain_debt(now);
        self.app_rate = rate.map(|(bitrate_bps, fps)| AppRate {
            bitrate_bps,
            fps,
            debt: self.app_rate.map_or(0, |previous| previous.debt),
            updated: now,
        });
    }

    pub fn restart_picture(&mut self) {
        self.reset_network_samples();
        if let Some(rate) = &mut self.app_rate {
            rate.debt = 0;
        }
        self.request_keyframe_with_reason(true, IdrReason::Initial);
    }

    fn reset_network_samples(&mut self) {
        self.in_flight.clear();
        self.in_flight_bytes = 0;
        self.opened_frames = MIN_IN_FLIGHT_FRAMES;
        self.healthy_acks_streak = 0;
        self.warmup_acks_left = QUEUE_WARMUP_ACKS;
        self.ewma_rtt_ms = 0.0;
        self.min_rtt_ms = 0.0;
        self.base_rtt_ms = 0.0;
        self.queue_delay_ms = 0.0;
        self.rtt_window.clear();
        self.recent_queue_delays.clear();
        self.delivery_window.clear();
        // Ignore late feedback about pictures from the previous controller.
        self.last_acked_seq = self.next_seq.saturating_sub(1);
    }

    fn drain_debt(&mut self, now: Instant) {
        let bps = self.target_bitrate_bps();
        if let Some(rate) = &mut self.app_rate {
            rate.drain(now, bps);
        }
    }

    /// Earliest time a new picture fits within 60 ms of outstanding video.
    pub fn pacing_deadline(&self) -> Option<Instant> {
        if self.pending_idr_reason == Some(IdrReason::ViewerRequest) {
            // A delta already in the encoder can finish after the request.
            return None;
        }
        self.app_rate?.deadline(self.target_bitrate_bps())
    }

    pub fn recommended_max_height(&self) -> Option<u32> {
        self.decode_max_height_cap
    }

    pub fn frame_interval(&self) -> Duration {
        let fps = self.target_fps().max(1) as u64;
        Duration::from_micros(1_000_000 / fps)
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn in_flight_bytes(&self) -> u32 {
        self.in_flight_bytes
    }

    /// Media frames that may be unacknowledged at once: `target_fps` over one round trip plus the
    /// queue allowance. A fixed count would hold the frame rate at `count / rtt` on a long link.
    pub fn in_flight_frame_limit(&self) -> usize {
        if self.queue_stands() {
            return MIN_IN_FLIGHT_FRAMES;
        }
        let window_secs = (self.base_rtt_ms + TARGET_QUEUE_MS) / 1000.0;
        let frames = (self.target_fps as f64 * window_secs).ceil() as usize;
        frames
            .min(self.opened_frames)
            .clamp(MIN_IN_FLIGHT_FRAMES, MAX_IN_FLIGHT_FRAMES)
    }

    /// Whether even the fastest of the latest round trips was slow. A lost packet holds up only
    /// the frames right behind it, while a full link holds up all of them.
    fn queue_stands(&self) -> bool {
        let fastest = self
            .rtt_window
            .iter()
            .rev()
            .take(STANDING_QUEUE_SAMPLES)
            .map(|&(_, v)| v)
            .fold(f64::INFINITY, f64::min);
        fastest.is_finite() && fastest - self.base_rtt_ms > QUEUE_DELAY_CONGESTION_MS
    }

    fn smoothed_queue_is_congested(&self) -> bool {
        self.queue_delay_ms > QUEUE_DELAY_CONGESTION_MS
            || (self.queue_delay_ms > 35.0 && self.queue_delay_trend_ms() > 15.0)
    }

    fn sustained_queue(&self) -> bool {
        let slow_acks = self
            .recent_queue_delays
            .iter()
            .rev()
            .take(2)
            .filter(|&&delay| delay > QUEUE_DELAY_CONGESTION_MS)
            .count();
        // A single slow RTT still limits frames in flight. A rate cut needs more evidence.
        slow_acks == 2
            || self.smoothed_queue_is_congested()
            || (self.rtt_window.len() >= 2 && self.queue_stands())
    }

    /// Whether the oldest frame in flight has waited longer than a healthy round trip.
    fn oldest_ack_overdue(&self, now: Instant) -> bool {
        let Some(oldest) = self.in_flight.front() else {
            return false;
        };
        let waited_ms = now
            .saturating_duration_since(oldest.sent_at)
            .as_secs_f64()
            * 1000.0;
        self.min_rtt_ms > 0.0 && waited_ms > self.min_rtt_ms + QUEUE_DELAY_CONGESTION_MS
    }

    /// Computes the byte-level in-flight window: `BWE * (min_rtt + 40 ms)`, clamped above a safe floor.
    pub fn in_flight_byte_budget(&self) -> u32 {
        if self.app_controls_rate() {
            return 0;
        }
        let base_rtt_ms = if self.min_rtt_ms > 0.0 && self.min_rtt_ms.is_finite() {
            self.min_rtt_ms
        } else {
            30.0
        };
        let window_secs = (base_rtt_ms + TARGET_QUEUE_MS) / 1000.0;
        let budget = ((self.estimated_bwe_bps / 8.0) * window_secs).round();
        if !budget.is_finite() || budget <= 0.0 {
            return MIN_IN_FLIGHT_BUDGET_BYTES;
        }
        (budget as u64)
            .clamp(MIN_IN_FLIGHT_BUDGET_BYTES as u64, u32::MAX as u64) as u32
    }

    pub fn is_paused(&self) -> bool {
        self.paused || self.target_fps() == 0
    }

    pub fn min_rtt_ms(&self) -> f64 {
        self.min_rtt_ms
    }

    pub fn queue_delay_ms(&self) -> f64 {
        self.queue_delay_ms
    }

    /// Allocates the next monotonic `rd/video` sequence number (`1, 2, 3, ...`).
    pub fn alloc_seq(&mut self) -> u32 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    /// Updates quality preset while preserving `transport_hint`, resetting target
    /// bitrate/FPS/decode-cap and requesting fresh config + IDR.
    pub fn set_preset(&mut self, preset: QualityPreset) {
        self.drain_debt(Instant::now());
        self.profile = preset_profile_for(preset, self.transport_hint);
        if !self.app_controls_rate() {
            self.estimated_bwe_bps = f64::from(self.profile.initial_bitrate_bps) / TARGET_BWE_UTILIZATION;
            self.target_bitrate_bps = self.profile.initial_bitrate_bps;
        }
        self.target_fps = self.profile.target_fps;
        self.jpeg_quality = self.profile.jpeg_quality;
        self.decode_max_height_cap = None;
        self.pending_idr_reason = Some(IdrReason::Reconfigure);
        self.emit_config = true;
        self.healthy_acks_streak = 0;
        self.slow_decode_streak = 0;
        self.fast_decode_streak = 0;
    }

    /// Alias for [`Self::set_preset`].
    pub fn set_quality(&mut self, preset: QualityPreset) {
        self.set_preset(preset);
    }

    /// Pauses or resumes video streaming. Resuming clears stale in-flight accounting and forces
    /// immediate `H264_CONFIG` + `H264_KEY` (or fresh `JPEG_FRAME`) delivery.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if !paused {
            self.in_flight.clear();
            self.in_flight_bytes = 0;
            self.delivery_window.clear();
            self.pending_idr_reason = Some(IdrReason::Initial);
            self.emit_config = true;
        }
    }

    /// Schedules an immediate keyframe for an explicit viewer request.
    pub fn request_keyframe(&mut self, with_config: bool) {
        self.request_keyframe_with_reason(with_config, IdrReason::ViewerRequest);
    }

    /// Schedules an immediate keyframe with an explicit diagnostic reason.
    pub fn request_keyframe_with_reason(&mut self, with_config: bool, reason: IdrReason) {
        if reason == IdrReason::ViewerRequest {
            if let Some(rate) = &mut self.app_rate {
                rate.debt = 0;
            }
        }
        if self.pending_idr_reason.is_none() || matches!(reason, IdrReason::Reconfigure | IdrReason::Initial) {
            self.pending_idr_reason = Some(reason);
        }
        if with_config {
            self.emit_config = true;
        }
    }

    /// Records that an ALREADY-ENCODED media frame had to be dropped before transmission
    /// (for example due to a transport credit timeout). Because the encoder advanced its reference
    /// state while the viewer never received this frame, the next frame MUST be an IDR keyframe.
    pub fn on_post_encode_drop(&mut self, now: Instant) {
        self.dropped_frames += 1;
        self.pending_idr_reason = Some(IdrReason::PostEncodeDrop);
        if !self.app_controls_rate() {
            self.healthy_acks_streak = 0;
            self.step_down_on_congestion(now, None);
        }
    }

    /// Evaluates whether a dirty captured frame should be encoded right now or dropped pre-encode.
    ///
    /// Pre-encode drops NEVER set `force_keyframe` because the encoder never sees the skipped frame.
    pub fn on_dirty_frame(&mut self, now: Instant) -> FrameDecision {
        if self.is_paused() || self.pacing_deadline().is_some_and(|due| now < due) {
            return FrameDecision::Drop;
        }

        let frame_limit_hit = self.in_flight.len() >= self.in_flight_frame_limit();
        let byte_budget_hit =
            !self.in_flight.is_empty() && self.in_flight_bytes >= self.in_flight_byte_budget();

        if frame_limit_hit || byte_budget_hit {
            self.dropped_frames += 1;
            // Notice: NEVER set `pending_idr_reason` here — pre-encode skip does not break DPB!
            // A full frame window alone is no congestion: on a long link the acks are on their way.
            let overdue = self.oldest_ack_overdue(now);
            if byte_budget_hit || overdue {
                self.healthy_acks_streak = 0;
                // A large frame can fill the budget even when ACKs are on time.
                if overdue || self.warmup_acks_left > 0 || self.sustained_queue() {
                    self.step_down_on_congestion(now, None);
                }
            }
            return FrameDecision::Drop;
        }

        let idr_reason = self.pending_idr_reason;
        let force_keyframe = idr_reason.is_some();
        let emit_config = self.emit_config;
        FrameDecision::Encode {
            force_keyframe,
            emit_config,
            bitrate_bps: self.target_bitrate_bps(),
            jpeg_quality: self.jpeg_quality,
            idr_reason,
        }
    }

    /// Records that a media frame (`H264_KEY`, `H264_DELTA`, or `JPEG_FRAME`) of `wire_bytes` bytes
    /// was transmitted with `seq`. `H264_CONFIG` packets are NOT passed here.
    pub fn on_media_frame_sent(
        &mut self,
        seq: u32,
        wire_bytes: u32,
        was_keyframe: bool,
        emitted_config: bool,
        now: Instant,
    ) {
        let bps = self.target_bitrate_bps();
        if let Some(rate) = &mut self.app_rate {
            rate.drain(now, bps);
            rate.debt += u128::from(wire_bytes) * 8_000_000_000;
        } else {
            self.sent_at_auto_rate = true;
            let tracked_bytes = wire_bytes.max(1);
            self.in_flight.push_back(InFlightEntry {
                seq,
                sent_at: now,
                bytes: tracked_bytes,
            });
            self.in_flight_bytes = self.in_flight_bytes.saturating_add(tracked_bytes);
        }
        self.sent_frames += 1;
        if was_keyframe {
            if let Some(reason) = self.pending_idr_reason.take() {
                match reason {
                    IdrReason::Initial => {
                        self.idr_reasons.initial = self.idr_reasons.initial.saturating_add(1);
                    }
                    IdrReason::Reconfigure => {
                        self.idr_reasons.reconfigure =
                            self.idr_reasons.reconfigure.saturating_add(1);
                    }
                    IdrReason::ViewerRequest => {
                        self.idr_reasons.viewer_request =
                            self.idr_reasons.viewer_request.saturating_add(1);
                    }
                    IdrReason::PostEncodeDrop => {
                        self.idr_reasons.post_encode_drop =
                            self.idr_reasons.post_encode_drop.saturating_add(1);
                    }
                }
            }
            self.keyframe_timestamps.push_back(now);
            self.prune_keyframe_window(now);
        }
        if emitted_config {
            self.emit_config = false;
        }
    }

    /// Processes a legacy `video.ack { seq, decodeMs }` without `recvAtUs` / `bytes`.
    pub fn on_ack(&mut self, seq: u32, decode_ms: Option<f64>, now: Instant) {
        self.on_ack_sample(
            AckSample {
                seq,
                decode_ms,
                recv_at_us: None,
                bytes: None,
            },
            now,
        );
    }

    /// Processes a `video.ack { seq, decodeMs?, recvAtUs?, bytes? }` message from the viewer.
    /// Returns `true` if `decode_ms` pressure changed `recommended_max_height()`.
    pub fn on_ack_sample(&mut self, ack: AckSample, now: Instant) -> bool {
        if self.app_controls_rate() {
            return self.observe_decode_time(ack.decode_ms, now);
        }
        if ack.seq <= self.last_acked_seq {
            return false;
        }
        self.last_acked_seq = ack.seq;

        let mut matched_entry: Option<InFlightEntry> = None;
        let mut cumulative_acked_bytes: u32 = 0;
        while let Some(front) = self.in_flight.front() {
            if front.seq <= ack.seq {
                let entry = self.in_flight.pop_front().unwrap();
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(entry.bytes);
                cumulative_acked_bytes = cumulative_acked_bytes.saturating_add(entry.bytes);
                if entry.seq == ack.seq {
                    matched_entry = Some(entry);
                }
            } else {
                break;
            }
        }

        let mut sample_queue_delay_ms = 0.0_f64;
        let mut measured_delivery_bps: Option<f64> = None;

        if let Some(entry) = matched_entry {
            let rtt_ms = now
                .saturating_duration_since(entry.sent_at)
                .as_secs_f64()
                * 1000.0;

            self.record_rtt_sample(rtt_ms, now);
            sample_queue_delay_ms = (rtt_ms - self.min_rtt_ms).max(0.0);
            self.queue_delay_ms = (self.ewma_rtt_ms - self.min_rtt_ms).max(0.0);
            if self.recent_queue_delays.len() >= 6 {
                self.recent_queue_delays.pop_front();
            }
            self.recent_queue_delays.push_back(sample_queue_delay_ms);

            // Prefer viewer-reported byte size when present, otherwise use sender-tracked wire bytes.
            let sample_bytes = ack
                .bytes
                .filter(|&b| b > 0)
                .unwrap_or(cumulative_acked_bytes.max(entry.bytes));
            measured_delivery_bps = self.record_delivery_sample(
                DeliverySample {
                    sent_at: entry.sent_at,
                    acked_at: now,
                    recv_at_us: ack.recv_at_us,
                    bytes: sample_bytes,
                },
            );
        }

        let resolution_changed = self.observe_decode_time(ack.decode_ms, now);

        // Network congestion / BWE adaptation driven strictly by queueing delay + delivery rate.
        // After idle the first RTT sets the rolling minimum, hiding a spike from the delay sample.
        let spike = sample_queue_delay_ms > QUEUE_DELAY_CONGESTION_MS
            || (self.warmup_acks_left == 0 && self.rtt_window.len() == 1 && self.queue_stands());
        let congested = if self.warmup_acks_left > 0 {
            if matched_entry.is_some() {
                self.warmup_acks_left -= 1;
            }
            spike || self.smoothed_queue_is_congested()
        } else if matched_entry.is_none() {
            return resolution_changed;
        } else {
            self.sustained_queue() || self.oldest_ack_overdue(now)
        };

        if congested {
            self.healthy_acks_streak = 0;
            self.step_down_on_congestion(now, measured_delivery_bps);
        } else if spike {
            // Do not treat this as a healthy ACK or let a delivery burst raise BWE.
            self.healthy_acks_streak = 0;
        } else {
            // Pull BWE upward immediately when active delivery measurements exceed our current estimate.
            if let Some(measured) = measured_delivery_bps {
                if measured > self.estimated_bwe_bps
                    && now.saturating_duration_since(self.last_bitrate_step_at)
                        >= CONGESTION_STEP_COOLDOWN
                {
                    self.adjust_bwe_smoothly(measured, now);
                }
            }

            self.opened_frames = (self.opened_frames + 1).min(MAX_IN_FLIGHT_FRAMES);
            self.healthy_acks_streak = self.healthy_acks_streak.saturating_add(1);
            if self.healthy_acks_streak >= RECOVERY_HEALTHY_STREAK
                && self.queue_delay_ms < 25.0
                && now.saturating_duration_since(self.last_bitrate_step_at) >= RECOVERY_STEP_COOLDOWN
            {
                self.step_up_on_recovery(now);
            }
        }

        resolution_changed
    }

    fn observe_decode_time(&mut self, decode_ms: Option<f64>, now: Instant) -> bool {
        if let Some(dms) = decode_ms.filter(|v| v.is_finite() && *v >= 0.0) {
            self.ewma_decode_ms = if self.ewma_decode_ms == 0.0 {
                dms
            } else {
                0.8 * self.ewma_decode_ms + 0.2 * dms
            };
            self.update_decode_resolution_cap(now)
        } else {
            false
        }
    }

    fn record_rtt_sample(&mut self, rtt_ms: f64, now: Instant) {
        let clamped_rtt = rtt_ms.max(0.5);
        self.rtt_window.push_back((now, clamped_rtt));
        while let Some(&(ts, _)) = self.rtt_window.front() {
            if now.saturating_duration_since(ts) > MIN_RTT_WINDOW {
                self.rtt_window.pop_front();
            } else {
                break;
            }
        }
        self.min_rtt_ms = self
            .rtt_window
            .iter()
            .map(|&(_, v)| v)
            .fold(f64::INFINITY, f64::min);
        if !self.min_rtt_ms.is_finite() {
            self.min_rtt_ms = clamped_rtt;
        }
        self.base_rtt_ms = if self.base_rtt_ms == 0.0 {
            clamped_rtt
        } else {
            self.base_rtt_ms.min(clamped_rtt)
        };
        self.ewma_rtt_ms = if self.ewma_rtt_ms == 0.0 {
            clamped_rtt
        } else {
            0.8 * self.ewma_rtt_ms + 0.2 * clamped_rtt
        };
    }

    fn queue_delay_trend_ms(&self) -> f64 {
        let n = self.recent_queue_delays.len();
        if n < 4 {
            return 0.0;
        }
        let half = n / 2;
        let older: f64 = self.recent_queue_delays.iter().take(half).sum::<f64>() / (half as f64);
        let newer: f64 =
            self.recent_queue_delays.iter().skip(n - half).sum::<f64>() / (half as f64);
        newer - older
    }

    fn record_delivery_sample(&mut self, sample: DeliverySample) -> Option<f64> {
        // Reset the active delivery cluster whenever there was an idle pause between frames
        // so static-screen pauses never falsely depress estimated bandwidth.
        if let Some(prev) = self.delivery_window.back() {
            if sample.sent_at.saturating_duration_since(prev.sent_at) > MAX_ACTIVE_SEND_GAP {
                self.delivery_window.clear();
            }
        }
        if self.delivery_window.len() >= 12 {
            self.delivery_window.pop_front();
        }
        self.delivery_window.push_back(sample);

        if self.delivery_window.len() < 2 {
            return None;
        }

        let first = self.delivery_window.front().unwrap();
        let last = self.delivery_window.back().unwrap();

        let sum_bytes: u64 = self
            .delivery_window
            .iter()
            .skip(1)
            .map(|s| s.bytes as u64)
            .sum();
        if sum_bytes == 0 {
            return None;
        }

        let send_dt = last
            .sent_at
            .saturating_duration_since(first.sent_at)
            .as_secs_f64();

        // Prefer viewer receive timestamps (`recvAtUs`) when monotonically present to eliminate
        // reverse-path ACK jitter; fall back cleanly to local ACK arrival intervals for older viewers.
        let recv_dt = match (first.recv_at_us, last.recv_at_us) {
            (Some(t0), Some(t1)) if t1 > t0 => (t1 - t0) as f64 / 1_000_000.0,
            _ => last
                .acked_at
                .saturating_duration_since(first.acked_at)
                .as_secs_f64(),
        };

        let dt = recv_dt.max(send_dt);
        if dt < 0.005 {
            return None;
        }
        Some((sum_bytes as f64 * 8.0) / dt)
    }

    fn update_decode_resolution_cap(&mut self, now: Instant) -> bool {
        let preset_max_h = if self.profile.max_height == 0 {
            2160
        } else {
            self.profile.max_height
        };
        let current_h = self.decode_max_height_cap.unwrap_or(preset_max_h);

        if self.ewma_decode_ms > DECODE_OVERLOAD_MS {
            self.slow_decode_streak = self.slow_decode_streak.saturating_add(1);
            self.fast_decode_streak = 0;
            if self.slow_decode_streak >= DECODE_STEP_DOWN_STREAK
                && now.saturating_duration_since(self.last_resolution_step_at)
                    >= DECODE_STEP_DOWN_COOLDOWN
            {
                if let Some(&lower) = RESOLUTION_LADDER.iter().find(|&&h| h < current_h) {
                    self.decode_max_height_cap = Some(lower);
                    self.last_resolution_step_at = now;
                    self.slow_decode_streak = 0;
                    self.pending_idr_reason = Some(IdrReason::Reconfigure);
                    self.emit_config = true;
                    return true;
                }
            }
        } else if self.ewma_decode_ms < DECODE_RECOVER_MS && self.decode_max_height_cap.is_some() {
            self.fast_decode_streak = self.fast_decode_streak.saturating_add(1);
            self.slow_decode_streak = 0;
            if self.fast_decode_streak >= DECODE_STEP_UP_STREAK
                && now.saturating_duration_since(self.last_resolution_step_at)
                    >= DECODE_STEP_UP_COOLDOWN
            {
                let next_higher = RESOLUTION_LADDER
                    .iter()
                    .rev()
                    .copied()
                    .find(|&h| h > current_h && h <= preset_max_h);
                self.decode_max_height_cap = match next_higher {
                    Some(h) if h < preset_max_h => Some(h),
                    _ => None,
                };
                self.last_resolution_step_at = now;
                self.fast_decode_streak = 0;
                self.pending_idr_reason = Some(IdrReason::Reconfigure);
                self.emit_config = true;
                return true;
            }
        } else {
            self.slow_decode_streak = 0;
        }
        false
    }

    fn adjust_bwe_smoothly(&mut self, desired_bwe_bps: f64, now: Instant) {
        self.last_bitrate_step_at = now;
        let min_bwe = (self.profile.min_bitrate_bps as f64) / TARGET_BWE_UTILIZATION;
        let max_bwe = (self.profile.max_bitrate_bps as f64) / TARGET_BWE_UTILIZATION;
        let clamped_desired = desired_bwe_bps.clamp(min_bwe, max_bwe);

        let low_bound = self.estimated_bwe_bps * (1.0 - MAX_BITRATE_RAMP_FRACTION);
        let high_bound = self.estimated_bwe_bps * (1.0 + MAX_BITRATE_RAMP_FRACTION);
        self.estimated_bwe_bps = clamped_desired.clamp(low_bound, high_bound).clamp(min_bwe, max_bwe);

        let raw_target = (self.estimated_bwe_bps * TARGET_BWE_UTILIZATION)
            .round()
            .clamp(
                self.profile.min_bitrate_bps as f64,
                self.profile.max_bitrate_bps as f64,
            );
        let prev = self.target_bitrate_bps as f64;
        let ramped = raw_target
            .clamp(
                prev * (1.0 - MAX_BITRATE_RAMP_FRACTION),
                prev * (1.0 + MAX_BITRATE_RAMP_FRACTION),
            )
            .round() as u32;
        self.target_bitrate_bps =
            ramped.clamp(self.profile.min_bitrate_bps, self.profile.max_bitrate_bps);
    }

    fn step_down_on_congestion(&mut self, now: Instant, measured_delivery_bps: Option<f64>) {
        if now.saturating_duration_since(self.last_bitrate_step_at) < CONGESTION_STEP_COOLDOWN {
            return;
        }
        let target_bwe = match measured_delivery_bps {
            Some(m) if m > 0.0 && m < self.estimated_bwe_bps => {
                // Blend toward observed delivery rate, smoothly capped at -15% per step.
                0.5 * self.estimated_bwe_bps + 0.5 * m
            }
            _ => self.estimated_bwe_bps * (1.0 - MAX_BITRATE_RAMP_FRACTION),
        };
        self.adjust_bwe_smoothly(target_bwe, now);

        if self.target_bitrate_bps <= self.profile.min_bitrate_bps + 200_000 {
            self.target_fps = self.target_fps.saturating_sub(5).max(self.profile.min_fps);
        }
        if self.jpeg_quality > 45 {
            self.jpeg_quality = self.jpeg_quality.saturating_sub(5).max(45);
        }
    }

    fn step_up_on_recovery(&mut self, now: Instant) {
        let probed_bwe = self.estimated_bwe_bps * 1.10;
        self.adjust_bwe_smoothly(probed_bwe, now);

        if self.target_fps < self.profile.target_fps {
            self.target_fps = (self.target_fps + 5).min(self.profile.target_fps);
        }
        if self.jpeg_quality < self.profile.jpeg_quality {
            self.jpeg_quality = (self.jpeg_quality + 3).min(self.profile.jpeg_quality);
        }
    }

    fn prune_keyframe_window(&mut self, now: Instant) {
        while let Some(&ts) = self.keyframe_timestamps.front() {
            if now.saturating_duration_since(ts) > KEYFRAME_RATE_WINDOW {
                self.keyframe_timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn keyframes_last_minute(&mut self, now: Instant) -> u32 {
        self.prune_keyframe_window(now);
        self.keyframe_timestamps.len() as u32
    }

    pub fn stats_at(&mut self, now: Instant) -> AbrStats {
        self.prune_keyframe_window(now);
        self.stats()
    }

    pub fn stats(&self) -> AbrStats {
        AbrStats {
            preset: self.profile.preset,
            target_bitrate_bps: self.target_bitrate_bps(),
            estimated_bandwidth_bps: self.estimated_bandwidth_bps(),
            target_fps: self.target_fps(),
            recommended_max_height: self.decode_max_height_cap,
            in_flight: self.in_flight.len(),
            in_flight_bytes: self.in_flight_bytes,
            in_flight_byte_budget: self.in_flight_byte_budget(),
            dropped_frames: self.dropped_frames,
            sent_frames: self.sent_frames,
            ewma_decode_ms: self.ewma_decode_ms,
            ewma_rtt_ms: self.ewma_rtt_ms,
            min_rtt_ms: self.min_rtt_ms,
            queue_delay_ms: self.queue_delay_ms,
            keyframes_last_minute: self.keyframe_timestamps.len() as u32,
            idr_reasons: self.idr_reasons,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_encode_drop_never_forces_idr_while_post_encode_drop_does() {
        let mut abr = AbrController::new(QualityPreset::Auto);
        let t0 = Instant::now();

        // Frame 1: initial frame requires config + keyframe (IdrReason::Initial).
        let d1 = abr.on_dirty_frame(t0);
        assert!(matches!(
            d1,
            FrameDecision::Encode {
                force_keyframe: true,
                emit_config: true,
                idr_reason: Some(IdrReason::Initial),
                ..
            }
        ));
        let _config_seq = abr.alloc_seq();
        let s1 = abr.alloc_seq();
        abr.on_media_frame_sent(s1, 10_000, true, true, t0);
        assert_eq!(abr.in_flight_count(), 1);

        // Frames 2..4 allowed up to MIN_IN_FLIGHT_FRAMES == 4 (within byte budget).
        for i in 1..MIN_IN_FLIGHT_FRAMES {
            let ti = t0 + Duration::from_millis((i as u64) * 16);
            let di = abr.on_dirty_frame(ti);
            assert!(matches!(
                di,
                FrameDecision::Encode {
                    force_keyframe: false,
                    emit_config: false,
                    ..
                }
            ));
            let seq = abr.alloc_seq();
            abr.on_media_frame_sent(seq, 4_000, false, false, ti);
        }
        assert_eq!(abr.in_flight_count(), MIN_IN_FLIGHT_FRAMES);

        // Frame 5: MUST DROP pre-encode because in_flight == 4.
        let d5 = abr.on_dirty_frame(t0 + Duration::from_millis(80));
        assert_eq!(d5, FrameDecision::Drop);
        assert_eq!(abr.stats().dropped_frames, 1);

        // ACK s1 frees a slot -> next frame MUST remain a normal delta P-frame (NO IDR storm!).
        abr.on_ack(s1, Some(3.0), t0 + Duration::from_millis(90));
        assert_eq!(abr.in_flight_count(), MIN_IN_FLIGHT_FRAMES - 1);
        let d6 = abr.on_dirty_frame(t0 + Duration::from_millis(95));
        assert!(
            matches!(
                d6,
                FrameDecision::Encode {
                    force_keyframe: false,
                    emit_config: false,
                    idr_reason: None,
                    ..
                }
            ),
            "pre-encode drop must NEVER force IDR, got {d6:?}"
        );

        // Now simulate an actual post-encode drop (e.g., transport credit timeout after encode).
        abr.on_post_encode_drop(t0 + Duration::from_millis(100));
        let d7 = abr.on_dirty_frame(t0 + Duration::from_millis(105));
        assert!(matches!(
            d7,
            FrameDecision::Encode {
                force_keyframe: true,
                emit_config: false,
                idr_reason: Some(IdrReason::PostEncodeDrop),
                ..
            }
        ));
        let s7 = abr.alloc_seq();
        abr.on_media_frame_sent(s7, 20_000, true, false, t0 + Duration::from_millis(105));
        let st = abr.stats_at(t0 + Duration::from_millis(105));
        assert_eq!(st.idr_reasons.initial, 1);
        assert_eq!(st.idr_reasons.post_encode_drop, 1);
        assert_eq!(st.keyframes_last_minute, 2);
    }

    #[test]
    fn high_baseline_rtt_without_queueing_delay_does_not_trigger_congestion() {
        let mut abr = AbrController::new(QualityPreset::Crisp);
        let initial = abr.target_bitrate_bps();
        let t0 = Instant::now();

        // Simulate a 220 ms transcontinental link with steady RTT (~220-230 ms -> queue delay <= 10 ms).
        for i in 0..25u64 {
            let send_t = t0 + Duration::from_millis(i * 40);
            let seq = abr.alloc_seq();
            abr.on_media_frame_sent(seq, 25_000, i == 0, i == 0, send_t);
            let rtt_ms = 220 + (i % 3) * 4;
            abr.on_ack_sample(
                AckSample {
                    seq,
                    decode_ms: Some(4.0),
                    recv_at_us: Some((i * 40_000) + 1_000_000),
                    bytes: Some(25_000),
                },
                send_t + Duration::from_millis(rtt_ms),
            );
        }

        assert!(
            abr.target_bitrate_bps() >= initial,
            "steady 220ms RTT must NOT collapse bitrate: got {} < {}",
            abr.target_bitrate_bps(),
            initial
        );
        assert!(abr.min_rtt_ms() >= 219.0);
        assert!(abr.queue_delay_ms() < 20.0);
    }

    /// What a viewer gets from a screen that changes 60 times a second.
    struct LinkRun {
        fps: f64,
        /// Median time from sending a frame to its arrival.
        delay_ms: f64,
    }

    /// Runs 30 s of such a screen through `on_dirty_frame` over an in-order link and reports the
    /// last 20 s. A frame that `lost` picks arrives one round trip late, with those behind it.
    fn run_link(
        abr: &mut AbrController,
        rtt_ms: f64,
        link_bps: f64,
        lost: fn(u32) -> bool,
    ) -> LinkRun {
        let frames = drive_link(abr, rtt_ms, link_bps, 0..30 * 60, |_, frame| {
            if lost(frame.seq) {
                frame.stall = rtt_ms / 1000.0;
            }
        });
        let mut delays: Vec<_> = frames
            .iter()
            .filter(|&&(sent, _)| sent >= 10.0)
            .map(|&(sent, arrived)| (arrived - sent) * 1000.0)
            .collect();
        delays.sort_by(f64::total_cmp);
        LinkRun {
            fps: delays.len() as f64 / 20.0,
            delay_ms: delays[delays.len() / 2],
        }
    }

    struct LinkFrame {
        seq: u32,
        bytes: u32,
        bps: f64,
        stall: f64,
        ack: bool,
    }

    /// Each tick is a capture opportunity at 60 Hz. Return (sent, arrived) in seconds.
    fn drive_link(
        abr: &mut AbrController,
        rtt_ms: f64,
        link_bps: f64,
        ticks: impl IntoIterator<Item = u32>,
        shape: impl Fn(u32, &mut LinkFrame),
    ) -> Vec<(f64, f64)> {
        let start = abr.last_bitrate_step_at;
        let at = |secs: f64| start + Duration::from_secs_f64(secs);
        let one_way = rtt_ms / 2000.0;
        let mut on_the_way: VecDeque<(f64, u32, u32)> = VecDeque::new();
        let mut frames = Vec::new();
        let mut link_free = 0.0_f64;
        let mut last_arrival = 0.0_f64;
        let mut next_due = 0.0_f64;
        let mut last_sent: Option<f64> = None;

        for tick in ticks {
            let now = f64::from(tick) / 60.0;
            while let Some(&(arrival, seq, bytes)) = on_the_way.front() {
                if arrival + one_way > now {
                    break;
                }
                on_the_way.pop_front();
                abr.on_ack_sample(
                    AckSample {
                        seq,
                        decode_ms: None,
                        recv_at_us: Some((arrival * 1e6) as u64),
                        bytes: Some(bytes),
                    },
                    at(arrival + one_way),
                );
            }
            if now < next_due {
                continue;
            }
            let FrameDecision::Encode {
                force_keyframe,
                emit_config,
                bitrate_bps,
                ..
            } = abr.on_dirty_frame(at(now))
            else {
                continue;
            };
            // The encoder spends its bitrate over the time since the frame before.
            let bytes = match last_sent {
                Some(sent) => (f64::from(bitrate_bps) / 8.0 * (now - sent).min(0.25)) as u32,
                None => 120_000,
            };
            let seq = abr.alloc_seq();
            let mut frame = LinkFrame {
                seq,
                bytes,
                bps: link_bps,
                stall: 0.0,
                ack: true,
            };
            shape(tick, &mut frame);
            abr.on_media_frame_sent(seq, frame.bytes, force_keyframe, emit_config, at(now));
            link_free = link_free.max(now) + f64::from(frame.bytes) * 8.0 / frame.bps;
            last_arrival = last_arrival.max(link_free + one_way + frame.stall);
            frames.push((now, last_arrival));
            if frame.ack {
                on_the_way.push_back((last_arrival, seq, frame.bytes));
            }
            last_sent = Some(now);
            next_due = (next_due + abr.frame_interval().as_secs_f64()).max(now);
        }
        frames
    }

    fn direct_auto() -> AbrController {
        AbrController::new_with_transport(QualityPreset::Auto, Some(TransportHint::Direct))
    }

    #[test]
    fn long_round_trip_caps_neither_frame_rate_nor_bitrate() {
        // Four frames per 350 ms round trip would be 11 fps, at the lowest bitrate.
        let mut abr = direct_auto();
        let run = run_link(&mut abr, 350.0, 30e6, |_| false);
        assert!(run.fps > 55.0, "got {} fps", run.fps);
        assert!(run.delay_ms < 235.0, "got {} ms", run.delay_ms);
        assert!(abr.target_bitrate_bps() >= 10_000_000);
        assert!(abr.in_flight_frame_limit() > MIN_IN_FLIGHT_FRAMES);

        // A short link needs no more than the four frames.
        let mut abr = direct_auto();
        let run = run_link(&mut abr, 10.0, 100e6, |_| false);
        assert!(run.fps > 55.0, "got {} fps", run.fps);
        assert_eq!(abr.in_flight_frame_limit(), MIN_IN_FLIGHT_FRAMES);
    }

    #[test]
    fn link_below_the_lowest_bitrate_keeps_four_frames_in_flight() {
        // The queue never drains here, so more frames would only add seconds of delay.
        let mut abr = direct_auto();
        let run = run_link(&mut abr, 350.0, 1e6, |_| false);
        assert_eq!(abr.in_flight_frame_limit(), MIN_IN_FLIGHT_FRAMES);
        assert!(run.delay_ms < 1500.0, "got {} ms", run.delay_ms);
    }

    #[test]
    fn lost_packets_do_not_close_the_frame_window() {
        // Every 20th frame is sent again. Four frames in flight give 9 fps.
        let mut abr = direct_auto();
        let run = run_link(&mut abr, 350.0, 30e6, |seq| seq % 20 == 0);
        assert!(run.fps > 13.5, "got {} fps", run.fps);
    }

    // Keeping the startup rules throughout a run gives the pre-filter control case.
    fn unfiltered() -> AbrController {
        let mut abr = direct_auto();
        abr.warmup_acks_left = u32::MAX;
        abr
    }

    #[test]
    fn only_matched_acks_warm_up_the_filter_and_handback_resets_it() {
        for matched in [7, 8] {
            let mut abr = direct_auto();
            let start = abr.last_bitrate_step_at;
            let initial = abr.target_bitrate_bps();
            let unknown = abr.alloc_seq();
            abr.on_ack(unknown, None, start);
            let ticks = (0..matched).chain([24, 29]);
            drive_link(&mut abr, 5.0, f64::INFINITY, ticks, |tick, frame| {
                if tick == 24 {
                    frame.stall = 0.065;
                }
            });
            assert_eq!(abr.target_bitrate_bps() < initial, matched == 7);

            let late = abr.next_seq - 1;
            let now = start + Duration::from_millis(500);
            abr.set_video_rate(Some((3_000_000, 30)), now);
            abr.on_ack(late, None, now);
            assert_eq!(abr.target_bitrate_bps(), 3_000_000);
            abr.set_video_rate(None, now);
            abr.on_ack(late, None, now + Duration::from_millis(50));
            assert_eq!(abr.warmup_acks_left, QUEUE_WARMUP_ACKS);
            assert!(abr.recent_queue_delays.is_empty());
        }
    }

    #[test]
    fn one_slow_ack_holds_the_rate_but_two_cut_it() {
        let run = |mut abr: AbrController, spikes: u32| {
            // 5 ms RTT, no serialization delay. Keep the window clear while waiting for
            // the 70 ms round trip, which crosses both the cut and recovery cooldowns.
            let ticks = (0..47 + spikes).chain(53..58);
            drive_link(&mut abr, 5.0, f64::INFINITY, ticks, |tick, frame| {
                if (47..47 + spikes).contains(&tick) {
                    frame.stall = 0.065;
                }
            });
            assert_eq!(abr.min_rtt_ms(), 5.0);
            abr.target_bitrate_bps()
        };
        let initial = direct_auto().target_bitrate_bps();
        assert!(run(unfiltered(), 1) < initial);
        assert_eq!(run(direct_auto(), 1), initial);
        assert!(run(direct_auto(), 2) < initial);
    }

    fn after_idle_ack(healthy_acks: u64, rtt_ms: u64) -> (AbrController, Instant) {
        let mut abr = direct_auto();
        let start = abr.last_bitrate_step_at;
        for i in 0..healthy_acks {
            let sent = start + Duration::from_millis(i * 20);
            let seq = abr.alloc_seq();
            abr.on_media_frame_sent(seq, 10_000, i == 0, i == 0, sent);
            abr.on_ack(seq, None, sent + Duration::from_millis(5));
        }
        assert_eq!(abr.warmup_acks_left, 0);
        assert_eq!(abr.min_rtt_ms(), 5.0);

        let sent = start + Duration::from_secs(11);
        let seq = abr.alloc_seq();
        abr.on_media_frame_sent(seq, 10_000, false, false, sent);
        let ack = sent + Duration::from_millis(rtt_ms);
        abr.on_ack(seq, None, ack);
        (abr, ack)
    }

    #[test]
    fn first_slow_ack_after_idle_holds_the_rate_until_the_next_ack() {
        for (next_rtt_ms, expected_bps) in [(5, 10_000_000), (70, 8_500_000)] {
            let (mut abr, first_ack) = after_idle_ack(8, 70);
            assert_eq!(abr.in_flight_count(), 0);
            assert_eq!(abr.rtt_window.len(), 1);
            // This frame-window guard alone used to trigger a rate cut.
            assert!(abr.queue_stands());
            assert_eq!(abr.target_bitrate_bps(), 10_000_000);
            assert!(!abr.sustained_queue());

            let sent = first_ack + Duration::from_millis(20);
            let seq = abr.alloc_seq();
            abr.on_media_frame_sent(seq, 10_000, false, false, sent);
            abr.on_ack(seq, None, sent + Duration::from_millis(next_rtt_ms));
            assert_eq!(abr.target_bitrate_bps(), expected_bps);
        }
    }

    #[test]
    fn first_slow_ack_after_idle_does_not_complete_a_recovery_streak() {
        let (healthy, _) = after_idle_ack(9, 5);
        assert!(healthy.target_bitrate_bps() > 10_000_000);
        let (slow, _) = after_idle_ack(9, 70);
        assert_eq!(slow.target_bitrate_bps(), 10_000_000);
        assert_eq!(slow.healthy_acks_streak, 0);
    }

    #[test]
    fn brief_byte_budget_hit_after_one_slow_idle_ack_only_skips_encoding() {
        let (mut abr, first_ack) = after_idle_ack(8, 70);
        let sent = first_ack + Duration::from_millis(20);
        let seq = abr.alloc_seq();
        abr.on_media_frame_sent(seq, abr.in_flight_byte_budget(), false, false, sent);
        assert_eq!(
            abr.on_dirty_frame(sent + Duration::from_millis(17)),
            FrameDecision::Drop
        );
        assert_eq!(abr.target_bitrate_bps(), 10_000_000);
    }

    #[test]
    fn a_single_spike_with_a_rising_smoothed_queue_still_cuts_the_rate() {
        let mut abr = direct_auto();
        let initial = abr.target_bitrate_bps();
        drive_link(&mut abr, 5.0, f64::INFINITY, (0..=24).chain([36]), |tick, frame| {
            if tick == 24 {
                frame.stall = 0.180;
            }
        });
        assert!((35.0..60.0).contains(&abr.queue_delay_ms()));
        assert!(abr.queue_delay_trend_ms() > 15.0);
        assert!(abr.target_bitrate_bps() < initial);
    }

    #[test]
    fn a_short_byte_budget_hit_skips_encoding_without_cutting_the_rate() {
        let run = |mut abr: AbrController| {
            drive_link(&mut abr, 5.0, f64::INFINITY, 0..=26, |tick, frame| {
                if tick == 24 {
                    frame.bytes = 70_000;
                    frame.stall = 0.015;
                }
            });
            assert_eq!(abr.stats().dropped_frames, 1);
            assert_eq!(abr.in_flight_count(), 1);
            assert_eq!(abr.stats().idr_reasons.initial, 1);
            abr.target_bitrate_bps()
        };
        let initial = direct_auto().target_bitrate_bps();
        assert!(run(unfiltered()) < initial);
        assert_eq!(run(direct_auto()), initial);
    }

    #[test]
    fn full_window_with_an_overdue_ack_still_cuts_the_rate() {
        let mut abr = direct_auto();
        let initial = abr.target_bitrate_bps();
        drive_link(&mut abr, 5.0, f64::INFINITY, 0..=28, |tick, frame| {
            if tick == 24 {
                frame.bytes = 70_000;
                frame.ack = false;
            }
        });
        assert_eq!(abr.stats().dropped_frames, 4);
        assert!(abr.target_bitrate_bps() < initial);
    }

    #[test]
    fn filtering_preserves_delivery_latency_and_recovery_on_disrupted_links() {
        // Count only arrivals inside the run. Recovery is the time to receive 55 fresh
        // frames within one second after the disruption, excluding any queued backlog.
        let measure = |mut abr: AbrController, end: f64, shape: fn(u32, &mut LinkFrame)| {
            let frames = drive_link(&mut abr, 5.0, 30e6, 0..30 * 60, shape);
            let mut delays: Vec<_> = frames
                .iter()
                .filter(|&&(_, arrived)| arrived < 30.0)
                .map(|&(sent, arrived)| (arrived - sent) * 1000.0)
                .collect();
            delays.sort_by(f64::total_cmp);
            let fps = delays.len() as f64 / 30.0;
            let p95 = delays[(delays.len() * 95).div_ceil(100) - 1];
            let recovered = frames
                .windows(55)
                .find(|batch| batch[0].0 >= end && batch[54].1 - batch[0].0 <= 1.0)
                .expect("did not recover to 55 delivered fps");
            (fps, p95, recovered[54].1 - end)
        };
        let compare = |name: &str, end: f64, shape: fn(u32, &mut LinkFrame)| {
            let old = measure(unfiltered(), end, shape);
            let new = measure(direct_auto(), end, shape);
            assert!(
                new.0 >= old.0 && new.1 <= old.1 && new.2 <= old.2,
                "{name} (fps, P95 ms, recovery s): {new:?} vs {old:?}"
            );
        };
        compare("two slow confirmations", 2.1, |tick, frame| {
            if tick == 120 || tick == 121 {
                frame.stall = 0.065;
            }
        });
        compare("lost first ACK", 0.0, |_, frame| {
            if frame.seq == 1 {
                // Leave room for the next frame so its cumulative ACK can release both.
                frame.bytes = 60_000;
                frame.ack = false;
            }
        });
        compare("30 to 1 to 30 Mbps", 10.0, |tick, frame| {
            if (180..600).contains(&tick) {
                frame.bps = 1e6;
            }
        });
        compare("periodic stalls", 10.0, |tick, frame| {
            if (60..600).contains(&tick) && tick % 60 == 0 {
                frame.stall = 0.100;
            }
        });
    }

    #[test]
    fn queueing_delay_over_60ms_steps_down_bitrate_smoothly_within_15_percent() {
        let mut abr = AbrController::new(QualityPreset::Auto);
        let t0 = Instant::now();

        // Establish 20 ms baseline min_rtt.
        let s1 = abr.alloc_seq();
        abr.on_media_frame_sent(s1, 15_000, true, true, t0);
        abr.on_ack_sample(
            AckSample {
                seq: s1,
                decode_ms: Some(3.0),
                recv_at_us: Some(100_000),
                bytes: Some(15_000),
            },
            t0 + Duration::from_millis(20),
        );

        let before = abr.target_bitrate_bps();
        // Inject queueing delay spike: RTT = 110 ms -> queue_delay = 90 ms > 60 ms.
        let t1 = t0 + Duration::from_millis(500);
        let s2 = abr.alloc_seq();
        abr.on_media_frame_sent(s2, 15_000, false, false, t1);
        abr.on_ack_sample(
            AckSample {
                seq: s2,
                decode_ms: Some(3.0),
                recv_at_us: Some(690_000),
                bytes: Some(15_000),
            },
            t1 + Duration::from_millis(110),
        );

        let after = abr.target_bitrate_bps();
        assert!(after < before, "expected step down on 90ms queueing delay: {after} < {before}");
        let min_allowed = ((before as f64) * 0.85).floor() as u32;
        assert!(
            after >= min_allowed,
            "bitrate ramp must be smooth (<= 15% per step): {after} >= {min_allowed}"
        );
    }

    #[test]
    fn slow_decode_steps_down_resolution_only_and_never_collapses_bitrate() {
        let mut abr = AbrController::new(QualityPreset::Crisp); // 1440p
        let initial_bitrate = abr.target_bitrate_bps();
        let t0 = Instant::now();
        let mut caps_seen = Vec::new();

        for i in 0..12u64 {
            let send_t = t0 + Duration::from_millis(i * 400);
            let seq = abr.alloc_seq();
            abr.on_media_frame_sent(seq, 18_000, i == 0, i == 0, send_t);
            // Low network RTT (15 ms) but very slow viewer decode (42 ms > 28 ms).
            if abr.on_ack_sample(
                AckSample {
                    seq,
                    decode_ms: Some(42.0),
                    recv_at_us: Some(i * 400_000 + 1_000_000),
                    bytes: Some(18_000),
                },
                send_t + Duration::from_millis(15),
            ) {
                caps_seen.push(abr.recommended_max_height());
            }
        }

        assert_eq!(caps_seen, vec![Some(1080), Some(720)]);
        assert!(
            abr.target_bitrate_bps() >= initial_bitrate,
            "slow decode must NEVER collapse bitrate: {} >= {}",
            abr.target_bitrate_bps(),
            initial_bitrate
        );
    }

    #[test]
    fn byte_level_budget_gates_in_flight_without_deadlocking_empty_pipe() {
        let mut abr = AbrController::new(QualityPreset::Smooth);
        let t0 = Instant::now();
        let budget = abr.in_flight_byte_budget();
        assert!(budget >= MIN_IN_FLIGHT_BUDGET_BYTES);

        // Even a giant IDR larger than `budget` is allowed when `in_flight` is empty.
        assert!(matches!(abr.on_dirty_frame(t0), FrameDecision::Encode { .. }));
        let s1 = abr.alloc_seq();
        abr.on_media_frame_sent(s1, budget + 32_768, true, true, t0);
        assert_eq!(abr.in_flight_count(), 1);
        assert!(abr.in_flight_bytes() > budget);

        // Next frame is gated by byte budget even though in_flight (1) < MIN_IN_FLIGHT_FRAMES (4).
        assert_eq!(
            abr.on_dirty_frame(t0 + Duration::from_millis(20)),
            FrameDecision::Drop
        );

        // Once s1 is acknowledged, pipe opens again WITHOUT forcing IDR.
        abr.on_ack(s1, Some(3.0), t0 + Duration::from_millis(40));
        assert_eq!(abr.in_flight_bytes(), 0);
        assert!(matches!(
            abr.on_dirty_frame(t0 + Duration::from_millis(45)),
            FrameDecision::Encode {
                force_keyframe: false,
                ..
            }
        ));
    }

    #[test]
    fn unpause_forces_fresh_config_and_keyframe() {
        let mut abr = AbrController::new(QualityPreset::Crisp);
        let t0 = Instant::now();
        let seq = abr.alloc_seq();
        abr.on_media_frame_sent(seq, 20_000, true, true, t0);

        abr.set_paused(true);
        assert_eq!(
            abr.on_dirty_frame(t0 + Duration::from_millis(30)),
            FrameDecision::Drop
        );

        abr.set_paused(false);
        assert!(matches!(
            abr.on_dirty_frame(t0 + Duration::from_millis(60)),
            FrameDecision::Encode {
                force_keyframe: true,
                emit_config: true,
                idr_reason: Some(IdrReason::Initial),
                ..
            }
        ));
    }

    #[test]
    fn legacy_ack_without_recv_at_us_or_bytes_still_recovers_bitrate() {
        let mut abr = AbrController::new(QualityPreset::Auto);
        let initial = abr.target_bitrate_bps();
        let t0 = Instant::now();

        // Trigger congestion via post-encode drop after cooldown.
        abr.on_post_encode_drop(t0 + Duration::from_millis(500));
        let lowered = abr.target_bitrate_bps();
        assert!(lowered < initial);

        let mut t = t0 + Duration::from_millis(600);
        for _ in 0..25 {
            t += Duration::from_millis(90);
            let s = abr.alloc_seq();
            abr.on_media_frame_sent(s, 12_000, false, false, t);
            abr.on_ack(s, Some(4.0), t + Duration::from_millis(12));
        }
        assert!(abr.target_bitrate_bps() > lowered);
    }

    #[test]
    fn transport_aware_auto_profiles_and_set_preset_preserves_lan_hint() {
        let mut lan = AbrController::new_with_transport(
            QualityPreset::Auto,
            Some(TransportHint::Direct),
        );
        assert_eq!(lan.transport_hint(), Some(TransportHint::Direct));
        assert_eq!(lan.profile().max_height, 0);
        assert_eq!(lan.target_fps(), 60);
        assert_eq!(lan.target_bitrate_bps(), 10_000_000);
        assert_eq!(lan.profile().max_bitrate_bps, 20_000_000);

        // Toggle Auto -> Smooth -> Auto MUST preserve TransportHint::Direct!
        lan.set_preset(QualityPreset::Smooth);
        assert_eq!(lan.transport_hint(), Some(TransportHint::Direct));
        assert_eq!(lan.profile().max_height, 720);
        assert_eq!(lan.target_fps(), 30);
        assert_eq!(lan.target_bitrate_bps(), 1_500_000);

        lan.set_preset(QualityPreset::Auto);
        assert_eq!(lan.transport_hint(), Some(TransportHint::Direct));
        assert_eq!(lan.profile().max_height, 0);
        assert_eq!(lan.target_fps(), 60);
        assert_eq!(lan.target_bitrate_bps(), 10_000_000);
        assert_eq!(lan.profile().max_bitrate_bps, 20_000_000);

        // Slow-decode ladder from LAN Auto (2160p) steps down 2160 -> 1440 -> 1080 -> 720 -> 540.
        let t0 = Instant::now();
        let mut caps_seen = Vec::new();
        for i in 0..24u64 {
            let send_t = t0 + Duration::from_millis(i * 400);
            let seq = lan.alloc_seq();
            lan.on_media_frame_sent(seq, 25_000, i == 0, i == 0, send_t);
            if lan.on_ack_sample(
                AckSample {
                    seq,
                    decode_ms: Some(45.0),
                    recv_at_us: Some(i * 400_000 + 1_000_000),
                    bytes: Some(25_000),
                },
                send_t + Duration::from_millis(5),
            ) {
                caps_seen.push(lan.recommended_max_height());
            }
        }
        assert_eq!(
            caps_seen,
            vec![Some(1440), Some(1080), Some(720), Some(540)]
        );

        // WAN / omitted Auto uses the 1440p / 5-12 Mbps profile.
        for transport in [Some(TransportHint::P2p), Some(TransportHint::Relay), None] {
            let wan = AbrController::new_with_transport(QualityPreset::Auto, transport);
            assert_eq!(wan.transport_hint(), transport);
            assert_eq!(wan.profile().max_height, 1440);
            assert_eq!(wan.target_fps(), 60);
            assert_eq!(wan.target_bitrate_bps(), 5_000_000);
            assert_eq!(wan.profile().max_bitrate_bps, 12_000_000);
        }
    }
}
