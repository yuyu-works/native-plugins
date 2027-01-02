//! One system-output tap per host. The app fans this stream out to listening viewers.
use crate::mute::Signal;
use bytes::Bytes;
use opusic_sys as opus;
use rd_ipc::{PortError, StreamBusHandle, StreamSendError};
use std::sync::{atomic::Ordering, Arc};
use std::{ffi::c_void, time::Duration};
use tokio::sync::mpsc;

const FRAME: usize = 960;
const SAMPLES: usize = FRAME * 2;
const MAX_PACKET: usize = 1275;
const FAILED: &str = "audio_failed";
const UNSUPPORTED: &str = "audio_unsupported";
type Result<T> = std::result::Result<T, &'static str>;

struct Encoder {
    state: *mut opus::OpusEncoder,
    seq: u32,
    silent: u8,
    gap: bool,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus::opus_encoder_destroy(self.state) }
    }
}

impl Encoder {
    fn new() -> Result<Self> {
        let mut error = 0;
        let state = unsafe {
            opus::opus_encoder_create(48000, 2, opus::OPUS_APPLICATION_AUDIO, &mut error)
        };
        if state.is_null() {
            return Err(FAILED);
        }
        let encoder = Self {
            state,
            seq: 0,
            silent: 0,
            gap: false,
        };
        for (key, value) in [
            (opus::OPUS_SET_BITRATE_REQUEST, 96000i32),
            (opus::OPUS_SET_INBAND_FEC_REQUEST, 1),
            (opus::OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5),
        ] {
            if unsafe { opus::opus_encoder_ctl(state, key, value) } != 0 {
                return Err(FAILED);
            }
        }
        Ok(encoder)
    }

    fn encode(&mut self, pcm: &[f32; SAMPLES], timestamp: u64) -> Result<Option<Bytes>> {
        self.silent = if pcm.iter().all(|v| *v == 0.) {
            self.silent.saturating_add(1)
        } else {
            0
        };
        if self.silent >= 10 {
            self.gap = true;
            return Ok(None);
        }
        let mut packet = vec![0; 16 + MAX_PACKET];
        let size = unsafe {
            opus::opus_encode_float(
                self.state,
                pcm.as_ptr(),
                FRAME as i32,
                packet[16..].as_mut_ptr(),
                MAX_PACKET as i32,
            )
        };
        if size <= 0 {
            return Err(FAILED);
        }
        packet.truncate(16 + size as usize);
        packet[0] = 1;
        packet[1] = std::mem::take(&mut self.gap) as u8;
        packet[2..4].copy_from_slice(&(size as u16).to_be_bytes());
        packet[4..8].copy_from_slice(&self.seq.to_be_bytes());
        packet[8..16].copy_from_slice(&timestamp.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        Ok(Some(Bytes::from(packet)))
    }
}

struct Input {
    encoder: Encoder,
    pcm: [f32; SAMPLES],
    used: usize,
    timestamp: u64,
    first_sample: Option<u64>,
    next_us: Option<u64>,
    tx: mpsc::Sender<Bytes>,
    failed: bool,
    signal: Arc<Signal>,
}

impl Input {
    fn new(tx: mpsc::Sender<Bytes>) -> Result<Self> {
        Ok(Self {
            encoder: Encoder::new()?,
            pcm: [0.; SAMPLES],
            used: 0,
            timestamp: 0,
            first_sample: None,
            next_us: None,
            tx,
            failed: false,
            signal: Arc::default(),
        })
    }

    fn alive(&self) -> bool {
        !self.failed && !self.tx.is_closed()
    }

    fn discontinuity(&mut self) {
        self.used = 0;
        self.next_us = None;
        self.encoder.gap = true;
        self.encoder.silent = 0;
        // Drop Opus lookahead from the previous device as well as any partial PCM.
        unsafe { opus::opus_encoder_ctl(self.encoder.state, opus::OPUS_RESET_STATE) };
    }

    #[cfg(any(windows, test))]
    fn route(&mut self, id: String, since: u64) {
        // Only the mute evidence changes. A reopened capture reports its own gap.
        self.signal.route(id, since);
    }

    #[cfg(any(target_os = "macos", test))]
    fn feed(&mut self, samples: &[f32], start: u64) -> Result<()> {
        self.feed_timed(samples, start, Some(start))
    }

    fn feed_timed(&mut self, samples: &[f32], start: u64, sample_time: Option<u64>) -> Result<()> {
        // Allow clock rounding and small driver jitter, but never join distant samples.
        if self
            .next_us
            .is_some_and(|next| next.abs_diff(start) > 5_000)
        {
            self.discontinuity();
        }
        self.next_us = Some(start + samples.len() as u64 * 1_000_000 / 96_000);
        let mut pos = 0;
        while pos < samples.len() {
            if self.used == 0 {
                self.timestamp = start + pos as u64 * 1_000_000 / 96000;
                self.first_sample = sample_time.map(|t| t + pos as u64 * 1_000_000 / 96000);
            } else {
                // Keep the oldest sample across callbacks, even if the driver
                // reports a small backward clock jump within our jitter margin.
                self.first_sample = self.first_sample.zip(sample_time).map(|(a, b)| a.min(b));
            }
            let count = (SAMPLES - self.used).min(samples.len() - pos);
            self.pcm[self.used..self.used + count].copy_from_slice(&samples[pos..pos + count]);
            self.used += count;
            pos += count;
            if self.used == SAMPLES {
                self.used = 0;
                let packet = self.encoder.encode(&self.pcm, self.timestamp)?;
                if self.encoder.silent == 0 {
                    if let Some(first) = self.first_sample {
                        self.signal.frame(first);
                    }
                }
                if let Some(packet) = packet {
                    if self.tx.try_send(packet).is_err() {
                        self.encoder.gap = true;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native {
    use super::*;
    #[cfg(target_os = "macos")]
    type Callback = unsafe extern "C" fn(*mut c_void, *const f32, u32, u64) -> i32;
    #[cfg(windows)]
    type Callback = unsafe extern "C" fn(*mut c_void, *const f32, u32, u64, u64) -> i32;
    #[cfg(windows)]
    type Route = unsafe extern "C" fn(*mut c_void, *const u16, u32, u64);
    extern "C" {
        fn rd_audio_available() -> i32;
        fn rd_audio_run(
            context: *mut c_void,
            callback: Callback,
            #[cfg(windows)] route: Route,
        ) -> i32;
    }

    #[cfg(windows)]
    unsafe extern "C" fn route(context: *mut c_void, id: *const u16, len: u32, since: u64) {
        let input = &mut *context.cast::<Input>();
        let id =
            String::from_utf16(std::slice::from_raw_parts(id, len as usize)).unwrap_or_default();
        input.route(id, since);
    }

    pub fn available() -> bool {
        unsafe { rd_audio_available() != 0 }
    }

    // The native side serializes all callbacks and detaches the context before returning.
    unsafe extern "C" fn samples(
        context: *mut c_void,
        data: *const f32,
        frames: u32,
        time: u64,
        #[cfg(windows)] first: u64,
    ) -> i32 {
        let input = &mut *context.cast::<Input>();
        // A null callback polls cancellation (0) or signals a discontinuity (1).
        if data.is_null() && time == 1 {
            input.discontinuity();
        } else if input.alive() && !data.is_null() {
            let pcm = std::slice::from_raw_parts(data, frames as usize * 2);
            #[cfg(windows)]
            let result = input.feed_timed(
                pcm,
                crate::platform::capture_clock_us().saturating_sub(time),
                (first != 0).then_some(first),
            );
            #[cfg(target_os = "macos")]
            let result = input.feed(pcm, time);
            input.failed = result.is_err();
        }
        input.alive() as i32
    }

    pub fn run(tx: mpsc::Sender<Bytes>, signal: Arc<Signal>) -> Result<()> {
        let mut input = Input::new(tx)?;
        input.signal = signal;
        if !input.alive() {
            return Ok(());
        }
        let context = (&mut input as *mut Input).cast();
        #[cfg(windows)]
        let code = unsafe { rd_audio_run(context, samples, route) };
        #[cfg(target_os = "macos")]
        let code = unsafe { rd_audio_run(context, samples) };
        match code {
            0 if !input.failed => Ok(()),
            1 => Err(UNSUPPORTED),
            2 => Err("audio_denied"),
            _ => Err(FAILED),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod native {
    use super::*;
    pub fn available() -> bool {
        false
    }
    pub fn run(_: mpsc::Sender<Bytes>, _: Arc<Signal>) -> Result<()> {
        Err(UNSUPPORTED)
    }
}

pub use native::available;

pub struct Capture {
    pub id: u32,
    pub signal: Arc<Signal>,
    sender: tokio::task::JoinHandle<()>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Dropping the receiver also stops an idle tap on its next poll.
        self.signal.closed.store(true, Ordering::Release);
        self.sender.abort();
    }
}

// The sender is cancellable, but spawn_blocking workers outlive their
// join handles. Keep the permit in the worker until the native tap exits.
async fn start_worker(
    run: impl FnOnce() -> Result<()> + Send + 'static,
) -> tokio::task::JoinHandle<Result<()>> {
    static TAP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let permit = TAP.lock().await;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        run()
    })
}

impl Capture {
    pub fn start(id: u32, bus: StreamBusHandle) -> Self {
        struct End(Arc<Signal>);
        impl Drop for End {
            fn drop(&mut self) {
                self.0.closed.store(true, Ordering::Release);
            }
        }
        let signal = Arc::<Signal>::default();
        let end = End(signal.clone());
        let sender = tokio::spawn(async move {
            let level = end.0.clone();
            let _end = end;
            let (tx, mut rx) = mpsc::channel(4);
            let worker = start_worker(move || native::run(tx, level)).await;
            let mut gap = false;
            while let Some(mut packet) = rx.recv().await {
                if gap {
                    let mut bytes = packet.to_vec();
                    bytes[1] |= 1;
                    packet = Bytes::from(bytes);
                }
                match bus
                    .send_frame_bytes(id, packet, Duration::from_millis(20))
                    .await
                {
                    Ok(()) => gap = false,
                    Err(StreamSendError::CreditTimeout) => gap = true,
                    Err(_) => return,
                }
            }
            let code = worker
                .await
                .ok()
                .and_then(|result| result.err())
                .unwrap_or(FAILED);
            let _ = bus
                .cancel_stream(id, Some(PortError::new(code, code)))
                .await;
        });
        Self { id, sender, signal }
    }
}

#[cfg(test)]
#[path = "audio_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::test_feeder;
