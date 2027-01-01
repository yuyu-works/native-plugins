//! Async local `0600` Stream Bus client (Unix Domain Socket on Unix, Named Pipe on Windows)
//! with 32-byte token authentication, zero-copy `Bytes` 256 KiB chunking, race-free `Notify`
//! credit wakeups, and strict per-stream `CREDIT` windows.

use crate::bus_frame::{
    decode_credit_payload, decode_hex_token_32, decode_open_payload, encode_ack_payload,
    encode_bus_header, encode_credit_payload, encode_error_payload, AckPayload, BusFrame,
    BusFrameDecoder, BusFrameType, BusProtocolError, OpenPayload, PortError, BUS_HEADER_BYTES,
    DEFAULT_STREAM_WINDOW_BYTES, MAX_BUS_FRAME_PAYLOAD_BYTES,
};
use bytes::Bytes;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSlice};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Notify};

const CONTINUATION_CHUNK_TIMEOUT: Duration = Duration::from_secs(5);

/// Inbound events delivered from the Stream Bus socket to the plugin engine.
#[derive(Debug)]
pub enum BusEvent {
    Open {
        stream_id: u32,
        payload: OpenPayload,
    },
    Data {
        stream_id: u32,
        data: Bytes,
    },
    End {
        stream_id: u32,
    },
    Cancel {
        stream_id: u32,
        reason: Option<String>,
    },
    Disconnected {
        reason: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamSendError {
    StreamClosed,
    TransportClosed,
    /// Timed out waiting for credit before any byte of this payload was committed onto the stream.
    /// The caller can safely drop this frame and keep the stream alive.
    CreditTimeout,
    /// Timed out waiting for credit mid-payload after initial bytes were already emitted.
    PartialCreditTimeout,
    Protocol(BusProtocolError),
}

impl fmt::Display for StreamSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StreamClosed => write!(f, "stream is closed"),
            Self::TransportClosed => write!(f, "stream bus transport disconnected"),
            Self::CreditTimeout => write!(f, "timed out waiting for peer stream credit"),
            Self::PartialCreditTimeout => {
                write!(f, "timed out waiting for peer stream credit mid-frame")
            }
            Self::Protocol(err) => write!(f, "protocol error: {err}"),
        }
    }
}

impl std::error::Error for StreamSendError {}

struct StreamFlowState {
    send_credit: u32,
    peer_init_window: u32,
    recv_window: u32,
    recv_consumed_unreported: u32,
    closed: bool,
    credit_notify: Arc<Notify>,
}

/// Cloneable handle for sending frames and managing flow control on an active Stream Bus connection.
#[derive(Clone)]
pub struct StreamBusHandle {
    tx: mpsc::Sender<BusFrame>,
    streams: Arc<Mutex<HashMap<u32, StreamFlowState>>>,
}

impl StreamBusHandle {
    /// Registers an accepted inbound stream and sends `ACK { ok: true, initWindow }`.
    pub async fn accept_stream(
        &self,
        stream_id: u32,
        peer_init_window: u32,
        local_recv_window: u32,
    ) -> Result<(), StreamSendError> {
        {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                stream_id,
                StreamFlowState {
                    send_credit: peer_init_window,
                    peer_init_window,
                    recv_window: local_recv_window,
                    recv_consumed_unreported: 0,
                    closed: false,
                    credit_notify: Arc::new(Notify::new()),
                },
            );
        }
        let payload = encode_ack_payload(&AckPayload::ok(local_recv_window))
            .map_err(StreamSendError::Protocol)?;
        self.tx
            .send(BusFrame {
                frame_type: BusFrameType::Ack,
                stream_id,
                payload: Bytes::from(payload),
            })
            .await
            .map_err(|_| StreamSendError::TransportClosed)
    }

    /// Rejects an inbound `OPEN` with `ACK { ok: false, error }`.
    pub async fn reject_stream(
        &self,
        stream_id: u32,
        code: &str,
        message: &str,
    ) -> Result<(), StreamSendError> {
        let payload = encode_ack_payload(&AckPayload::reject(code, message))
            .map_err(StreamSendError::Protocol)?;
        self.tx
            .send(BusFrame {
                frame_type: BusFrameType::Ack,
                stream_id,
                payload: Bytes::from(payload),
            })
            .await
            .map_err(|_| StreamSendError::TransportClosed)
    }

    /// Returns the remaining send credit (in bytes) currently available on `stream_id`.
    pub fn available_send_credit(&self, stream_id: u32) -> Option<u32> {
        let map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&stream_id)
            .filter(|s| !s.closed)
            .map(|s| s.send_credit)
    }

    /// Sends an arbitrary byte slice on `stream_id`, splitting into `<= 256 KiB` `DATA` frames.
    pub async fn send_data(
        &self,
        stream_id: u32,
        data: &[u8],
        chunk_wait_timeout: Duration,
    ) -> Result<(), StreamSendError> {
        self.send_bytes(stream_id, Bytes::copy_from_slice(data), chunk_wait_timeout)
            .await
    }

    /// Sends a zero-copy `Bytes` payload on `stream_id`, slicing into `<= 256 KiB` `DATA` frames
    /// without copying payload memory and strictly honoring the peer's `CREDIT` window.
    pub async fn send_bytes(
        &self,
        stream_id: u32,
        data: Bytes,
        chunk_wait_timeout: Duration,
    ) -> Result<(), StreamSendError> {
        if data.is_empty() {
            return Ok(());
        }
        let mut offset = 0usize;
        while offset < data.len() {
            let remaining = data.len() - offset;
            let deadline = Instant::now() + chunk_wait_timeout;
            let chunk_len = loop {
                let notified = {
                    let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
                    let state = map
                        .get_mut(&stream_id)
                        .ok_or(StreamSendError::StreamClosed)?;
                    if state.closed {
                        return Err(StreamSendError::StreamClosed);
                    }
                    if state.send_credit > 0 {
                        let take = remaining
                            .min(MAX_BUS_FRAME_PAYLOAD_BYTES)
                            .min(state.send_credit as usize);
                        state.send_credit -= take as u32;
                        break take;
                    }
                    // Pin and enable the waiter BEFORE dropping the lock so concurrent `CREDIT`
                    // notifications can never be lost between unlock and await.
                    let mut fut = Box::pin(Arc::clone(&state.credit_notify).notified_owned());
                    fut.as_mut().enable();
                    fut
                };

                let now = Instant::now();
                if now >= deadline {
                    return Err(if offset == 0 {
                        StreamSendError::CreditTimeout
                    } else {
                        StreamSendError::PartialCreditTimeout
                    });
                }
                let wait = deadline.saturating_duration_since(now);
                if tokio::time::timeout(wait, notified).await.is_err() {
                    return Err(if offset == 0 {
                        StreamSendError::CreditTimeout
                    } else {
                        StreamSendError::PartialCreditTimeout
                    });
                }
            };

            let slice = data.slice(offset..offset + chunk_len);
            self.tx
                .send(BusFrame {
                    frame_type: BusFrameType::Data,
                    stream_id,
                    payload: slice,
                })
                .await
                .map_err(|_| StreamSendError::TransportClosed)?;
            offset += chunk_len;
        }
        Ok(())
    }

    /// Sends a complete framed message (such as an `rd/video` packet) with atomic pre-commit credit
    /// reservation whenever the payload fits within the peer's initial window.
    ///
    /// If credit does not arrive within `credit_wait_timeout`, returns `Err(StreamSendError::CreditTimeout)`
    /// with ZERO bytes emitted onto the stream so the caller can drop only the current frame and
    /// continue streaming without desynchronizing the byte stream.
    pub async fn send_frame_bytes(
        &self,
        stream_id: u32,
        data: Bytes,
        credit_wait_timeout: Duration,
    ) -> Result<(), StreamSendError> {
        self.send_frame_while(stream_id, data, credit_wait_timeout, || true)
            .await
    }

    /// Validate after waiting for capacity. A cancelled partial write ends this byte stream.
    pub async fn send_frame_while(
        &self,
        stream_id: u32,
        data: Bytes,
        credit_wait_timeout: Duration,
        mut current: impl FnMut() -> bool,
    ) -> Result<(), StreamSendError> {
        if data.is_empty() {
            return Ok(());
        }

        let total_len = data.len();
        let deadline = Instant::now() + credit_wait_timeout;

        // Reserve either the full packet (when <= peer_init_window) or the first chunk atomically
        // before committing byte 0 onto the transport channel.
        let initial_reserved: usize = loop {
            let notified = {
                let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
                let state = map
                    .get_mut(&stream_id)
                    .ok_or(StreamSendError::StreamClosed)?;
                if state.closed {
                    return Err(StreamSendError::StreamClosed);
                }
                let peer_cap = (state.peer_init_window.max(state.send_credit) as usize).max(1);
                if total_len <= peer_cap {
                    if (state.send_credit as usize) >= total_len {
                        state.send_credit -= total_len as u32;
                        break total_len;
                    }
                } else {
                    let min_first = MAX_BUS_FRAME_PAYLOAD_BYTES.min(peer_cap);
                    if (state.send_credit as usize) >= min_first {
                        let take = (state.send_credit as usize)
                            .min(total_len)
                            .min(peer_cap);
                        state.send_credit -= take as u32;
                        break take;
                    }
                }
                let mut fut = Box::pin(Arc::clone(&state.credit_notify).notified_owned());
                fut.as_mut().enable();
                fut
            };

            let now = Instant::now();
            if now >= deadline {
                return Err(StreamSendError::CreditTimeout);
            }
            let wait = deadline.saturating_duration_since(now);
            if tokio::time::timeout(wait, notified).await.is_err() {
                return Err(StreamSendError::CreditTimeout);
            }
        };

        // Emit all initially reserved bytes in <= 256 KiB zero-copy chunks.
        let mut offset = 0usize;
        while offset < initial_reserved {
            let chunk_len = (initial_reserved - offset).min(MAX_BUS_FRAME_PAYLOAD_BYTES);
            let slice = data.slice(offset..offset + chunk_len);
            let slot = self
                .tx
                .reserve()
                .await
                .map_err(|_| StreamSendError::TransportClosed)?;
            if !current() {
                if offset != 0 {
                    return Err(StreamSendError::StreamClosed);
                }
                let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(state) = map.get_mut(&stream_id) {
                    state.send_credit = state.send_credit.saturating_add(initial_reserved as u32);
                    state.credit_notify.notify_waiters();
                }
                return Err(StreamSendError::CreditTimeout);
            }
            slot.send(BusFrame {
                frame_type: BusFrameType::Data,
                stream_id,
                payload: slice,
            });
            offset += chunk_len;
        }

        // If the packet exceeded `peer_init_window`, stream any remaining tail chunks.
        while offset < total_len {
            let remaining = total_len - offset;
            let chunk_deadline = Instant::now() + CONTINUATION_CHUNK_TIMEOUT;
            let chunk_len = loop {
                let notified = {
                    let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
                    let state = map
                        .get_mut(&stream_id)
                        .ok_or(StreamSendError::StreamClosed)?;
                    if state.closed {
                        return Err(StreamSendError::StreamClosed);
                    }
                    if state.send_credit > 0 {
                        let take = remaining
                            .min(MAX_BUS_FRAME_PAYLOAD_BYTES)
                            .min(state.send_credit as usize);
                        state.send_credit -= take as u32;
                        break take;
                    }
                    let mut fut = Box::pin(Arc::clone(&state.credit_notify).notified_owned());
                    fut.as_mut().enable();
                    fut
                };

                let now = Instant::now();
                if now >= chunk_deadline {
                    return Err(StreamSendError::PartialCreditTimeout);
                }
                let wait = chunk_deadline.saturating_duration_since(now);
                if tokio::time::timeout(wait, notified).await.is_err() {
                    return Err(StreamSendError::PartialCreditTimeout);
                }
            };

            let slice = data.slice(offset..offset + chunk_len);
            let slot = self
                .tx
                .reserve()
                .await
                .map_err(|_| StreamSendError::TransportClosed)?;
            if !current() {
                return Err(StreamSendError::StreamClosed);
            }
            slot.send(BusFrame {
                frame_type: BusFrameType::Data,
                stream_id,
                payload: slice,
            });
            offset += chunk_len;
        }

        Ok(())
    }

    /// Reports consumed inbound `DATA` bytes and emits a 4-byte BE `CREDIT` frame once the
    /// refill threshold (`25%` of `recv_window`, or `>= 16 KiB`) is reached.
    pub async fn report_consumed(&self, stream_id: u32, bytes: u32) -> Result<(), StreamSendError> {
        if bytes == 0 {
            return Ok(());
        }
        let grant = {
            let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = map.get_mut(&stream_id) else {
                return Ok(());
            };
            if state.closed {
                return Ok(());
            }
            state.recv_consumed_unreported = state.recv_consumed_unreported.saturating_add(bytes);
            let threshold = (state.recv_window / 4).clamp(1, 16 * 1024);
            if state.recv_consumed_unreported >= threshold {
                let grant = state.recv_consumed_unreported.min(state.recv_window);
                state.recv_consumed_unreported -= grant;
                Some(grant)
            } else {
                None
            }
        };

        if let Some(add_bytes) = grant {
            self.tx
                .send(BusFrame {
                    frame_type: BusFrameType::Credit,
                    stream_id,
                    payload: Bytes::copy_from_slice(&encode_credit_payload(add_bytes)),
                })
                .await
                .map_err(|_| StreamSendError::TransportClosed)?;
        }
        Ok(())
    }

    /// Sends a clean `END` frame (empty payload) and marks the stream closed locally.
    pub async fn end_stream(&self, stream_id: u32) -> Result<(), StreamSendError> {
        self.mark_closed(stream_id);
        self.tx
            .send(BusFrame {
                frame_type: BusFrameType::End,
                stream_id,
                payload: Bytes::new(),
            })
            .await
            .map_err(|_| StreamSendError::TransportClosed)
    }

    /// Sends a `CANCEL` frame with optional `PortError` and removes the stream.
    pub async fn cancel_stream(
        &self,
        stream_id: u32,
        error: Option<PortError>,
    ) -> Result<(), StreamSendError> {
        self.mark_closed(stream_id);
        let payload = encode_error_payload(error.as_ref()).map_err(StreamSendError::Protocol)?;
        self.tx
            .send(BusFrame {
                frame_type: BusFrameType::Cancel,
                stream_id,
                payload: Bytes::from(payload),
            })
            .await
            .map_err(|_| StreamSendError::TransportClosed)
    }

    /// Marks a stream closed and wakes any writer awaiting credit.
    pub fn mark_closed(&self, stream_id: u32) {
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = map.remove(&stream_id) {
            state.credit_notify.notify_waiters();
        }
    }

    /// Marks all streams closed (called on disconnect or `rd.disconnectAll`).
    pub fn close_all_streams(&self) {
        let mut map = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        for (_, state) in map.drain() {
            state.credit_notify.notify_waiters();
        }
    }
}

/// Active local Stream Bus client connection owning its event receiver and send handle.
pub struct StreamBusClient {
    pub handle: StreamBusHandle,
    pub events: mpsc::Receiver<BusEvent>,
}

impl StreamBusClient {
    /// Connects to the host's `0600` Unix Domain Socket (Unix) or Named Pipe (Windows),
    /// sends the raw 32-byte session authentication token, and starts async read/write pumps.
    pub async fn connect(socket_path: &str, token_hex: &str) -> io::Result<Self> {
        let token = decode_hex_token_32(token_hex)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        #[cfg(unix)]
        {
            let mut stream = tokio::net::UnixStream::connect(socket_path).await?;
            stream.write_all(&token).await?;
            stream.flush().await?;
            Ok(Self::from_async_stream(stream))
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            const ERROR_PIPE_BUSY: i32 = 231;
            let mut attempts = 0u32;
            let mut pipe = loop {
                match ClientOptions::new().open(socket_path) {
                    Ok(client) => break client,
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 20 => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(e) => return Err(e),
                }
            };
            pipe.write_all(&token).await?;
            pipe.flush().await?;
            Ok(Self::from_async_stream(pipe))
        }
    }

    /// Constructs a `StreamBusClient` over any `AsyncRead + AsyncWrite` stream (used internally and in tests).
    pub fn from_async_stream<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (write_tx, mut write_rx) = mpsc::channel::<BusFrame>(512);
        let (event_tx, event_rx) = mpsc::channel::<BusEvent>(512);
        let streams: Arc<Mutex<HashMap<u32, StreamFlowState>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let streams_for_writer = Arc::clone(&streams);
        tokio::spawn(async move {
            while let Some(frame) = write_rx.recv().await {
                match encode_bus_header(frame.frame_type, frame.stream_id, frame.payload.len()) {
                    Ok(hdr) => {
                        if write_frame_vectored(&mut writer, &hdr, &frame.payload)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "[yuyu-remote-desktop] refusing to encode invalid bus frame: {err}"
                        );
                    }
                }
            }
            let _ = writer.shutdown().await;
            let mut map = streams_for_writer.lock().unwrap_or_else(|e| e.into_inner());
            for (_, st) in map.drain() {
                st.credit_notify.notify_waiters();
            }
        });

        let streams_for_reader = Arc::clone(&streams);
        tokio::spawn(async move {
            let mut decoder = BusFrameDecoder::new();
            let mut buf = vec![0u8; 64 * 1024];
            let disconnect_reason = loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break "stream bus EOF".to_string(),
                    Ok(n) => match decoder.push(&buf[..n]) {
                        Ok(frames) => {
                            let mut open = true;
                            for frame in frames {
                                if !dispatch_inbound_frame(frame, &streams_for_reader, &event_tx)
                                    .await
                                {
                                    open = false;
                                    break;
                                }
                            }
                            if !open {
                                break "event receiver dropped".to_string();
                            }
                        }
                        Err(err) => break format!("stream bus protocol error: {err}"),
                    },
                    Err(err) => break format!("stream bus read error: {err}"),
                }
            };

            {
                let mut map = streams_for_reader.lock().unwrap_or_else(|e| e.into_inner());
                for (_, st) in map.drain() {
                    st.credit_notify.notify_waiters();
                }
            }
            let _ = event_tx
                .send(BusEvent::Disconnected {
                    reason: disconnect_reason,
                })
                .await;
        });

        Self {
            handle: StreamBusHandle {
                tx: write_tx,
                streams,
            },
            events: event_rx,
        }
    }
}

async fn write_frame_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    hdr: &[u8; BUS_HEADER_BYTES],
    payload: &[u8],
) -> io::Result<()> {
    let mut h_off = 0usize;
    let mut p_off = 0usize;
    while h_off < hdr.len() || p_off < payload.len() {
        let written = if h_off < hdr.len() && p_off < payload.len() {
            let slices = [
                IoSlice::new(&hdr[h_off..]),
                IoSlice::new(&payload[p_off..]),
            ];
            writer.write_vectored(&slices).await?
        } else if h_off < hdr.len() {
            writer.write(&hdr[h_off..]).await?
        } else {
            writer.write(&payload[p_off..]).await?
        };
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "stream bus write returned 0 bytes",
            ));
        }
        let h_rem = hdr.len() - h_off;
        if written <= h_rem {
            h_off += written;
        } else {
            h_off = hdr.len();
            p_off += written - h_rem;
        }
    }
    Ok(())
}

async fn dispatch_inbound_frame(
    frame: BusFrame,
    streams: &Arc<Mutex<HashMap<u32, StreamFlowState>>>,
    event_tx: &mpsc::Sender<BusEvent>,
) -> bool {
    match frame.frame_type {
        BusFrameType::Open => match decode_open_payload(&frame.payload) {
            Ok(mut payload) => {
                if payload.init_window.is_none() {
                    payload.init_window = Some(DEFAULT_STREAM_WINDOW_BYTES);
                }
                event_tx
                    .send(BusEvent::Open {
                        stream_id: frame.stream_id,
                        payload,
                    })
                    .await
                    .is_ok()
            }
            Err(err) => {
                eprintln!(
                    "[yuyu-remote-desktop] malformed OPEN payload on stream {}: {err}",
                    frame.stream_id
                );
                true
            }
        },
        BusFrameType::Data => event_tx
            .send(BusEvent::Data {
                stream_id: frame.stream_id,
                data: frame.payload,
            })
            .await
            .is_ok(),
        BusFrameType::Credit => {
            if let Some(add_bytes) = decode_credit_payload(&frame.payload) {
                let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(state) = map.get_mut(&frame.stream_id) {
                    if !state.closed {
                        state.send_credit = state.send_credit.saturating_add(add_bytes);
                        state.credit_notify.notify_waiters();
                    }
                }
            }
            true
        }
        BusFrameType::End => {
            {
                let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(state) = map.remove(&frame.stream_id) {
                    state.credit_notify.notify_waiters();
                }
            }
            event_tx
                .send(BusEvent::End {
                    stream_id: frame.stream_id,
                })
                .await
                .is_ok()
        }
        BusFrameType::Cancel | BusFrameType::Error => {
            {
                let mut map = streams.lock().unwrap_or_else(|e| e.into_inner());
                if frame.stream_id == 0 {
                    for (_, state) in map.drain() {
                        state.credit_notify.notify_waiters();
                    }
                } else if let Some(state) = map.remove(&frame.stream_id) {
                    state.credit_notify.notify_waiters();
                }
            }
            let reason = if frame.payload.is_empty() {
                None
            } else {
                String::from_utf8(frame.payload.to_vec()).ok()
            };
            event_tx
                .send(BusEvent::Cancel {
                    stream_id: frame.stream_id,
                    reason,
                })
                .await
                .is_ok()
        }
        BusFrameType::Ack => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus_frame::{encode_bus_frame, encode_open_payload, BusFrameDecoder};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn retired_frame_returns_credit_before_the_first_write() {
        let (io, _peer) = tokio::io::duplex(1024);
        let bus = StreamBusClient::from_async_stream(io).handle;
        bus.accept_stream(4, 32, 32).await.unwrap();
        let result = bus
            .send_frame_while(
                4,
                Bytes::from_static(b"picture"),
                Duration::from_secs(1),
                || false,
            )
            .await;
        assert_eq!(result, Err(StreamSendError::CreditTimeout));
        assert_eq!(bus.available_send_credit(4), Some(32));
    }

    #[tokio::test]
    async fn audio_packets_keep_flowing_across_video_retirement_and_resume() {
        let (io, mut peer) = tokio::io::duplex(1024);
        let bus = StreamBusClient::from_async_stream(io).handle;
        let (video, audio) = (4, 6);
        for stream in [video, audio] {
            bus.accept_stream(stream, 32, 32).await.unwrap();
        }
        let timeout = Duration::from_millis(20);
        for current in [true, false, false, true] {
            let result = bus
                .send_frame_while(video, Bytes::from_static(b"picture"), timeout, || current)
                .await;
            if current {
                result.unwrap();
            } else {
                assert_eq!(result, Err(StreamSendError::CreditTimeout));
            }
            bus.send_frame_bytes(audio, Bytes::from_static(b"opus"), timeout)
                .await
                .unwrap();
        }
        assert_eq!(bus.available_send_credit(audio), Some(16));
        assert_eq!(bus.available_send_credit(video), Some(18));

        drop(bus);
        let mut wire = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), peer.read_to_end(&mut wire))
            .await
            .unwrap()
            .unwrap();
        let streams: Vec<_> = BusFrameDecoder::new()
            .push(&wire)
            .unwrap()
            .into_iter()
            .filter(|frame| frame.frame_type == BusFrameType::Data)
            .map(|frame| frame.stream_id)
            .collect();
        assert_eq!(streams, [video, audio, audio, audio, video, audio]);
    }

    #[tokio::test]
    async fn enforces_credit_window_and_splits_payloads_over_256kib() {
        let (client_io, mut server_io) = tokio::io::duplex(1024 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);

        // Host opens stream 2 with a small 64 KiB initial window.
        let open_frame = BusFrame {
            frame_type: BusFrameType::Open,
            stream_id: 2,
            payload: Bytes::from(
                encode_open_payload(&OpenPayload {
                    host_id: None,
                    plugin_id: None,
                    channel: "rd/video".into(),
                    init_window: Some(64 * 1024),
                    meta: Some(BTreeMap::new()),
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                })
                .unwrap(),
            ),
        };
        server_io
            .write_all(&encode_bus_frame(&open_frame).unwrap())
            .await
            .unwrap();

        let ev = client.events.recv().await.unwrap();
        let (sid, init_win) = match ev {
            BusEvent::Open { stream_id, payload } => (stream_id, payload.init_window.unwrap()),
            other => panic!("expected Open, got {other:?}"),
        };
        assert_eq!(sid, 2);
        assert_eq!(init_win, 64 * 1024);

        client
            .handle
            .accept_stream(sid, init_win, 256 * 1024)
            .await
            .unwrap();

        // Send a 300 KiB payload (> 256 KiB and > 64 KiB initial window) via zero-copy Bytes.
        let big_payload = Bytes::from((0..(300 * 1024)).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let handle = client.handle.clone();
        let payload_clone = big_payload.clone();
        let send_task = tokio::spawn(async move {
            handle
                .send_bytes(sid, payload_clone, Duration::from_secs(3))
                .await
                .unwrap();
        });

        let mut dec = BusFrameDecoder::new();
        let mut received = Vec::new();
        let mut saw_ack = false;
        let mut data_chunks = 0usize;
        let mut read_buf = vec![0u8; 64 * 1024];

        while received.len() < big_payload.len() {
            let n = server_io.read(&mut read_buf).await.unwrap();
            assert!(n > 0);
            for frame in dec.push(&read_buf[..n]).unwrap() {
                match frame.frame_type {
                    BusFrameType::Ack => {
                        saw_ack = true;
                    }
                    BusFrameType::Data => {
                        assert!(frame.payload.len() <= MAX_BUS_FRAME_PAYLOAD_BYTES);
                        assert!(frame.payload.len() <= 64 * 1024);
                        data_chunks += 1;
                        received.extend_from_slice(&frame.payload);
                        // Grant credit back after reading each chunk.
                        let credit = BusFrame {
                            frame_type: BusFrameType::Credit,
                            stream_id: sid,
                            payload: Bytes::copy_from_slice(&encode_credit_payload(
                                frame.payload.len() as u32,
                            )),
                        };
                        server_io
                            .write_all(&encode_bus_frame(&credit).unwrap())
                            .await
                            .unwrap();
                    }
                    other => panic!("unexpected frame {other:?}"),
                }
            }
        }

        send_task.await.unwrap();
        assert!(saw_ack);
        assert!(data_chunks >= 5); // 300 KiB / 64 KiB = 5 chunks
        assert_eq!(received.as_slice(), big_payload.as_ref());
    }

    #[tokio::test]
    async fn never_loses_credit_wakeup_under_rapid_zero_credit_transitions() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);

        let open_frame = BusFrame {
            frame_type: BusFrameType::Open,
            stream_id: 4,
            payload: Bytes::from(
                encode_open_payload(&OpenPayload {
                    host_id: None,
                    plugin_id: None,
                    channel: "rd/video".into(),
                    init_window: Some(1024),
                    meta: None,
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                })
                .unwrap(),
            ),
        };
        server_io
            .write_all(&encode_bus_frame(&open_frame).unwrap())
            .await
            .unwrap();
        let _ = client.events.recv().await.unwrap();
        client.handle.accept_stream(4, 1024, 65_536).await.unwrap();

        let iterations = 200usize;
        let handle = client.handle.clone();
        let sender = tokio::spawn(async move {
            let chunk = Bytes::from(vec![0x5Au8; 1024]);
            for _ in 0..iterations {
                handle
                    .send_frame_bytes(4, chunk.clone(), Duration::from_millis(500))
                    .await
                    .expect("credit wakeup must never be lost");
            }
        });

        let mut dec = BusFrameDecoder::new();
        let mut got_bytes = 0usize;
        let mut buf = vec![0u8; 8192];
        while got_bytes < iterations * 1024 {
            let n = server_io.read(&mut buf).await.unwrap();
            assert!(n > 0);
            for frame in dec.push(&buf[..n]).unwrap() {
                if frame.frame_type == BusFrameType::Data {
                    got_bytes += frame.payload.len();
                    let credit = BusFrame {
                        frame_type: BusFrameType::Credit,
                        stream_id: 4,
                        payload: Bytes::copy_from_slice(&encode_credit_payload(
                            frame.payload.len() as u32,
                        )),
                    };
                    server_io
                        .write_all(&encode_bus_frame(&credit).unwrap())
                        .await
                        .unwrap();
                }
            }
        }
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn atomic_frame_credit_timeout_drops_only_current_frame_without_stream_corruption() {
        let (client_io, mut server_io) = tokio::io::duplex(256 * 1024);
        let mut client = StreamBusClient::from_async_stream(client_io);

        let open_frame = BusFrame {
            frame_type: BusFrameType::Open,
            stream_id: 6,
            payload: Bytes::from(
                encode_open_payload(&OpenPayload {
                    host_id: None,
                    plugin_id: None,
                    channel: "rd/video".into(),
                    init_window: Some(4096),
                    meta: None,
                    peer_device_id: None,
                    peer_device_name: None,
                    via: None,
                })
                .unwrap(),
            ),
        };
        server_io
            .write_all(&encode_bus_frame(&open_frame).unwrap())
            .await
            .unwrap();
        let _ = client.events.recv().await.unwrap();
        client.handle.accept_stream(6, 4096, 65_536).await.unwrap();

        // Exhaust all 4096 bytes of initial credit with frame 1.
        let frame1 = Bytes::from(vec![0x11u8; 4096]);
        client
            .handle
            .send_frame_bytes(6, frame1.clone(), Duration::from_millis(100))
            .await
            .unwrap();

        // Frame 2 must return CreditTimeout cleanly without writing partial bytes.
        let frame2_dropped = Bytes::from(vec![0x22u8; 2048]);
        let err = client
            .handle
            .send_frame_bytes(6, frame2_dropped, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert_eq!(err, StreamSendError::CreditTimeout);

        // Now server drains frame 1 and replenishes credit.
        let mut dec = BusFrameDecoder::new();
        let mut received = Vec::new();
        let mut buf = vec![0u8; 8192];
        while received.len() < 4096 {
            let n = server_io.read(&mut buf).await.unwrap();
            for frame in dec.push(&buf[..n]).unwrap() {
                if frame.frame_type == BusFrameType::Data {
                    received.extend_from_slice(&frame.payload);
                }
            }
        }
        assert_eq!(received.as_slice(), frame1.as_ref());

        let credit = BusFrame {
            frame_type: BusFrameType::Credit,
            stream_id: 6,
            payload: Bytes::copy_from_slice(&encode_credit_payload(4096)),
        };
        server_io
            .write_all(&encode_bus_frame(&credit).unwrap())
            .await
            .unwrap();

        // Frame 3 succeeds cleanly on the same stream with zero corruption from dropped frame 2!
        let frame3 = Bytes::from(vec![0x33u8; 1024]);
        client
            .handle
            .send_frame_bytes(6, frame3.clone(), Duration::from_millis(500))
            .await
            .unwrap();

        let mut received3 = Vec::new();
        while received3.len() < 1024 {
            let n = server_io.read(&mut buf).await.unwrap();
            for frame in dec.push(&buf[..n]).unwrap() {
                if frame.frame_type == BusFrameType::Data {
                    received3.extend_from_slice(&frame.payload);
                }
            }
        }
        assert_eq!(received3.as_slice(), frame3.as_ref());
    }
}
