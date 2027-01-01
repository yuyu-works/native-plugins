//! `rd/control` bidirectional length-prefixed UTF-8 JSON protocol messages.

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// 4-byte Big-Endian length header for `rd/control` JSON messages.
pub const CONTROL_HEADER_BYTES: usize = 4;

/// Maximum permitted `rd/control` UTF-8 JSON message payload size (64 KiB).
pub const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;

/// Display geometry and metadata reported to the host and remote clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub id: u32,
    pub index: u8,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub primary: bool,
}

/// OS capture and input permission status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsState {
    pub screen_recording: bool,
    pub accessibility: bool,
}

/// Remote viewer interaction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionMode {
    Control,
    View,
}

/// Adaptive video quality tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QualityPreset {
    Auto,
    Smooth,
    Crisp,
    Native,
}

/// Transport path hint passed by the host on `session.start` so `QualityPreset::Auto`
/// can select LAN-sharp vs WAN-adaptive profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportHint {
    Direct,
    P2p,
    Relay,
}

/// Negotiated video codec for a viewer session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodec {
    H264,
    Jpeg,
}

/// Pointer cursor semantic shape reported over `cursor.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CursorShape {
    Arrow,
    Ibeam,
    PointingHand,
    Crosshair,
    ResizeHorizontal,
    ResizeVertical,
}

/// Keyboard / mouse modifier keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModifierKey {
    Meta,
    Ctrl,
    Alt,
    Shift,
    /// Platform-neutral primary shortcut intent (Command on macOS, Control on Windows/Linux).
    Primary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButtonAction {
    Down,
    Up,
    Click,
    DoubleClick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ZoomPhase {
    Begin,
    Change,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyAction {
    Down,
    Up,
    Press,
}

/// Most clicks in a row a `mouseButton` event can stand for.
const MAX_CLICKS: u64 = 9;

/// Takes a count it cannot use for none at all, so that the click itself still arrives.
fn deserialize_clicks<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .filter(|clicks| (1..=MAX_CLICKS).contains(clicks))
        .map(|clicks| clicks as u8))
}

/// Remote desktop input events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RemoteDesktopInputEvent {
    #[serde(rename_all = "camelCase")]
    MouseMove { x: f64, y: f64 },
    #[serde(rename_all = "camelCase")]
    MouseMoveRel { dx: f64, dy: f64 },
    #[serde(rename_all = "camelCase")]
    MouseButton {
        button: MouseButton,
        action: MouseButtonAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<ModifierKey>,
        /// Which click in a row this is, from 1 to 9. Not used with `DoubleClick`.
        #[serde(
            default,
            deserialize_with = "deserialize_clicks",
            skip_serializing_if = "Option::is_none"
        )]
        clicks: Option<u8>,
    },
    #[serde(rename_all = "camelCase")]
    Wheel {
        delta_x: f64,
        delta_y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
    },
    Zoom {
        /// Fractional change since the previous event. Zero at begin and end.
        amount: f64,
        phase: ZoomPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
    },
    #[serde(rename_all = "camelCase")]
    Key {
        code: String,
        action: KeyAction,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<ModifierKey>,
    },
    #[serde(rename_all = "camelCase")]
    Text { text: String },
}

/// Runtime notice codes emitted by the plugin on `rd/control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeCode {
    UipiBlocked,
    /// Ends `UipiBlocked`: an ordinary window is in the foreground again.
    UipiCleared,
    PermissionLost,
    EncoderFallback,
    /// A screen saver hides the desktop, and this viewer may not close it because it only views.
    ScreenSaverViewOnly,
    /// A screen saver hides the desktop and asks for a sign-in when it ends.
    ScreenSaverProtected,
    /// A screen saver hides the desktop and could not be closed.
    ScreenSaverActive,
    /// Ends the three screen saver notices above.
    ScreenSaverCleared,
    /// The display this viewer looks at gives no picture yet. Its capture is being set up again.
    DisplayWaiting,
    /// Ends `DisplayWaiting`: the display gave a picture.
    DisplayReady,
}

/// Cumulative IDR keyframe generation counts broken down by cause.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdrReasonCounts {
    pub initial: u32,
    pub reconfigure: u32,
    pub viewer_request: u32,
    pub post_encode_drop: u32,
}

/// Smoothed per-frame pipeline stage timings in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameTimingMetrics {
    pub capture_to_encode_ms: f64,
    pub encode_ms: f64,
    pub encode_to_send_ms: f64,
    pub send_ms: f64,
}

fn default_mode() -> SessionMode {
    SessionMode::View
}

fn default_quality() -> QualityPreset {
    QualityPreset::Auto
}

fn default_codec() -> VideoCodec {
    VideoCodec::H264
}

fn default_map_primary() -> bool {
    true
}

fn default_local_cursor() -> bool {
    true
}

/// Both rate fields set the rate. Omitting both restores automatic control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum VideoRate {
    App {
        #[serde(rename = "bitrateBps")]
        bitrate_bps: u32,
        fps: u32,
    },
    Automatic {},
}

impl<'de> Deserialize<'de> for VideoRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Only a missing field may default to None. Even null must fail if present.
        fn present<'a, D: Deserializer<'a>>(d: D) -> Result<Option<u32>, D::Error> {
            u32::deserialize(d).map(Some)
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields {
            #[serde(default, deserialize_with = "present")]
            bitrate_bps: Option<u32>,
            #[serde(default, deserialize_with = "present")]
            fps: Option<u32>,
        }

        let fields = Fields::deserialize(deserializer)?;
        match (fields.bitrate_bps, fields.fps) {
            (Some(bitrate_bps), Some(fps)) => Ok(Self::App { bitrate_bps, fps }),
            (None, None) => Ok(Self::Automatic {}),
            (Some(_), None) => Err(serde::de::Error::missing_field("fps")),
            (None, Some(_)) => Err(serde::de::Error::missing_field("bitrateBps")),
        }
    }
}

/// Messages sent from the Yuyu Code Host to the plugin over `rd/control`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum HostControlMessage {
    #[serde(rename = "session.start", rename_all = "camelCase")]
    SessionStart {
        viewer_id: String,
        #[serde(default = "default_mode")]
        mode: SessionMode,
        #[serde(default = "default_quality")]
        quality: QualityPreset,
        #[serde(default = "default_codec")]
        codec: VideoCodec,
        #[serde(default)]
        display_index: u8,
        #[serde(default = "default_map_primary")]
        map_primary_modifier: bool,
        #[serde(default = "default_local_cursor")]
        local_cursor: bool,
        #[serde(default)]
        cursor_images: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport_hint: Option<TransportHint>,
    },
    #[serde(rename = "session.setMode", rename_all = "camelCase")]
    SessionSetMode { mode: SessionMode },
    #[serde(rename = "session.setQuality", rename_all = "camelCase")]
    SessionSetQuality { quality: QualityPreset },
    #[serde(rename = "session.selectDisplay", rename_all = "camelCase")]
    SessionSelectDisplay { display_index: u8 },
    #[serde(rename = "session.setModifierMap", rename_all = "camelCase")]
    SessionSetModifierMap { map_primary_modifier: bool },
    #[serde(rename = "session.setLocalCursor", rename_all = "camelCase")]
    SessionSetLocalCursor { local_cursor: bool },
    #[serde(rename = "video.pause", rename_all = "camelCase")]
    VideoPause { paused: bool },
    #[serde(rename = "video.rate")]
    VideoRate(VideoRate),
    #[serde(rename = "video.requestKeyframe")]
    VideoRequestKeyframe,
    #[serde(rename = "video.ack", rename_all = "camelCase")]
    VideoAck {
        seq: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decode_ms: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recv_at_us: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u32>,
    },
    #[serde(rename = "input", rename_all = "camelCase")]
    Input { event: RemoteDesktopInputEvent },
    /// Explicitly releases all currently held remote keys, modifiers, and mouse buttons
    /// (e.g., on viewer window blur or capture toggle).
    #[serde(rename = "input.releaseAll")]
    InputReleaseAll,
}

/// Messages sent from the plugin to the Yuyu Code Host over `rd/control`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PluginControlMessage {
    #[serde(rename = "capture.paused")]
    CapturePaused { reason: String },
    #[serde(rename = "capture.resumed", rename_all = "camelCase")]
    CaptureResumed {
        seq: u32,
        locked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_index: Option<u8>,
    },
    #[serde(rename = "session.ready", rename_all = "camelCase")]
    SessionReady {
        viewer_id: String,
        displays: Vec<DisplayInfo>,
        active_display_index: u8,
        codec: VideoCodec,
        hardware: bool,
        width: u32,
        height: u32,
    },
    #[serde(rename = "displays.changed", rename_all = "camelCase")]
    DisplaysChanged {
        displays: Vec<DisplayInfo>,
        active_display_index: u8,
    },
    #[serde(rename = "cursor.state", rename_all = "camelCase")]
    CursorState {
        x: f64,
        y: f64,
        visible: bool,
        shape: CursorShape,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
    },
    #[serde(rename = "cursor.image", rename_all = "camelCase")]
    CursorImage {
        id: String,
        width: u8,
        height: u8,
        hot_x: u8,
        hot_y: u8,
        png: String,
    },
    #[serde(rename = "notice", rename_all = "camelCase")]
    Notice { code: NoticeCode, message: String },
    #[serde(rename = "session.stats", rename_all = "camelCase")]
    SessionStats {
        fps: f64,
        bitrate_bps: u32,
        estimated_bandwidth_bps: u32,
        width: u32,
        height: u32,
        rtt_ms: f64,
        min_rtt_ms: f64,
        queue_delay_ms: f64,
        decode_ms: f64,
        in_flight_frames: u32,
        in_flight_bytes: u32,
        dropped_frames: u64,
        keyframes_last_minute: u32,
        idr_reasons: IdrReasonCounts,
        timing: FrameTimingMetrics,
        hardware: bool,
        local_cursor: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlDecodeError {
    EmptyMessage,
    MessageTooLarge(usize),
    InvalidJson(String),
}

impl fmt::Display for ControlDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyMessage => write!(f, "control message body cannot be empty"),
            Self::MessageTooLarge(n) => {
                write!(f, "control message length {n} exceeds limit {MAX_CONTROL_MESSAGE_BYTES}")
            }
            Self::InvalidJson(msg) => write!(f, "invalid control JSON message: {msg}"),
        }
    }
}

impl std::error::Error for ControlDecodeError {}

/// Serializes any `rd/control` message with a 4-byte Big-Endian UTF-8 byte length prefix.
pub fn encode_control_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, ControlDecodeError> {
    Ok(encode_control_message_bytes(msg)?.to_vec())
}

/// Serializes any `rd/control` message directly into a zero-copy `Bytes` buffer with a 4-byte BE length prefix.
pub fn encode_control_message_bytes<T: Serialize>(msg: &T) -> Result<Bytes, ControlDecodeError> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| ControlDecodeError::InvalidJson(e.to_string()))?;
    if body.is_empty() {
        return Err(ControlDecodeError::EmptyMessage);
    }
    if body.len() > MAX_CONTROL_MESSAGE_BYTES {
        return Err(ControlDecodeError::MessageTooLarge(body.len()));
    }
    let mut out = BytesMut::with_capacity(CONTROL_HEADER_BYTES + body.len());
    out.put_u32(body.len() as u32);
    out.put_slice(&body);
    Ok(out.freeze())
}

/// What every `rd/control` message has, whichever version it comes from.
#[derive(Deserialize)]
struct MessageType {
    #[serde(rename = "type")]
    kind: String,
}

/// Incremental streaming decoder for 4-byte BE length-prefixed UTF-8 JSON messages on `rd/control`.
#[derive(Debug, Default)]
pub struct ControlMessageDecoder {
    buf: Vec<u8>,
}

impl ControlMessageDecoder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Decodes every whole message and fails on the first one `T` does not have.
    pub fn push<T: for<'de> Deserialize<'de>>(
        &mut self,
        chunk: &[u8],
    ) -> Result<Vec<T>, ControlDecodeError> {
        self.push_skipping(chunk, |_, _| false)
    }

    /// Like `push`, but a message `T` does not have, or with a value it does not have, is dropped
    /// when `may_skip` says so of its `type` and the reason. What is not a message at all, an
    /// object with a `type`, still fails.
    pub fn push_skipping<T: for<'de> Deserialize<'de>>(
        &mut self,
        chunk: &[u8],
        mut may_skip: impl FnMut(&str, &str) -> bool,
    ) -> Result<Vec<T>, ControlDecodeError> {
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }
        let mut messages = Vec::new();
        let mut offset = 0usize;
        while self.buf.len() - offset >= CONTROL_HEADER_BYTES {
            let len = u32::from_be_bytes([
                self.buf[offset],
                self.buf[offset + 1],
                self.buf[offset + 2],
                self.buf[offset + 3],
            ]) as usize;
            if len == 0 {
                return Err(ControlDecodeError::EmptyMessage);
            }
            if len > MAX_CONTROL_MESSAGE_BYTES {
                return Err(ControlDecodeError::MessageTooLarge(len));
            }
            let total = CONTROL_HEADER_BYTES + len;
            if self.buf.len() - offset < total {
                break;
            }
            let slice = &self.buf[offset + CONTROL_HEADER_BYTES..offset + total];
            match serde_json::from_slice::<T>(slice) {
                Ok(msg) => messages.push(msg),
                Err(err) => {
                    let reason = err.to_string();
                    let skipped = serde_json::from_slice::<MessageType>(slice)
                        .is_ok_and(|message| may_skip(&message.kind, &reason));
                    if !skipped {
                        return Err(ControlDecodeError::InvalidJson(reason));
                    }
                }
            }
            offset += total;
        }
        if offset > 0 {
            self.buf.drain(..offset);
        }
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_images_require_an_explicit_opt_in() {
        for flag in [None, Some(false), Some(true)] {
            let mut wire = serde_json::json!({"type":"session.start","viewerId":"v"});
            if let Some(value) = flag {
                wire["cursorImages"] = value.into();
            }
            let start: HostControlMessage = serde_json::from_value(wire).unwrap();
            let parsed = serde_json::to_value(start).unwrap();
            assert_eq!(parsed["cursorImages"].as_bool().unwrap_or(false), flag == Some(true));
        }
    }

    #[test]
    fn custom_cursor_messages_keep_the_legacy_shape() {
        for wire in [
            serde_json::json!({"type":"cursor.state","x":0.25,"y":0.5,"visible":true,
                               "shape":"pointingHand"}),
            serde_json::json!({"type":"cursor.state","x":0.25,"y":0.5,"visible":true,
                               "shape":"pointingHand","image":"0123456789abcdef"}),
            serde_json::json!({"type":"cursor.image","id":"0123456789abcdef","width":32,
                               "height":24,"hotX":5,"hotY":7,"png":"AQID"}),
        ] {
            let msg: PluginControlMessage = serde_json::from_value(wire.clone()).unwrap();
            let bytes = encode_control_message(&msg).unwrap();
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes[4..]).unwrap(), wire);
        }
    }

    #[test]
    fn round_trips_all_host_and_plugin_control_messages() {
        let host_msgs = vec![
            HostControlMessage::SessionStart {
                viewer_id: "viewer-1".into(),
                mode: SessionMode::Control,
                quality: QualityPreset::Auto,
                codec: VideoCodec::H264,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: Some(TransportHint::Direct),
            },
            HostControlMessage::SessionStart {
                viewer_id: "viewer-2".into(),
                mode: SessionMode::View,
                quality: QualityPreset::Auto,
                codec: VideoCodec::H264,
                display_index: 0,
                map_primary_modifier: false,
                local_cursor: true,
                cursor_images: false,
                transport_hint: Some(TransportHint::P2p),
            },
            HostControlMessage::SessionStart {
                viewer_id: "viewer-3".into(),
                mode: SessionMode::View,
                quality: QualityPreset::Smooth,
                codec: VideoCodec::Jpeg,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: false,
                cursor_images: false,
                transport_hint: Some(TransportHint::Relay),
            },
            HostControlMessage::SessionSetMode { mode: SessionMode::View },
            HostControlMessage::SessionSetQuality { quality: QualityPreset::Crisp },
            HostControlMessage::SessionSelectDisplay { display_index: 1 },
            HostControlMessage::SessionSetModifierMap { map_primary_modifier: false },
            HostControlMessage::SessionSetLocalCursor { local_cursor: false },
            HostControlMessage::VideoPause { paused: true },
            HostControlMessage::VideoRequestKeyframe,
            HostControlMessage::VideoAck {
                seq: 42,
                decode_ms: Some(5.1),
                recv_at_us: Some(1_234_567),
                bytes: Some(18_432),
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::MouseMove { x: 0.5, y: 0.25 },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::MouseMoveRel { dx: 14.0, dy: -6.5 },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::MouseButton {
                    button: MouseButton::Left,
                    action: MouseButtonAction::DoubleClick,
                    x: Some(0.5),
                    y: Some(0.5),
                    modifiers: vec![ModifierKey::Meta, ModifierKey::Shift],
                    clicks: None,
                },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::MouseButton {
                    button: MouseButton::Left,
                    action: MouseButtonAction::Click,
                    x: Some(0.5),
                    y: Some(0.5),
                    modifiers: vec![],
                    clicks: Some(3),
                },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Wheel {
                    delta_x: 0.0,
                    delta_y: -40.0,
                    x: Some(0.3),
                    y: Some(0.7),
                },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Key {
                    code: "KeyC".into(),
                    action: KeyAction::Press,
                    modifiers: vec![ModifierKey::Ctrl],
                },
            },
            HostControlMessage::Input {
                event: RemoteDesktopInputEvent::Text { text: "你好世界🚀".into() },
            },
            HostControlMessage::InputReleaseAll,
        ];

        let mut wire = Vec::new();
        for msg in &host_msgs {
            wire.extend_from_slice(&encode_control_message(msg).expect("encode"));
        }

        let mut dec = ControlMessageDecoder::new();
        let mut decoded = Vec::new();
        for chunk in wire.chunks(13) {
            decoded.extend(dec.push::<HostControlMessage>(chunk).expect("decode"));
        }
        assert_eq!(decoded, host_msgs);

        let plugin_msgs = vec![
            PluginControlMessage::SessionReady {
                viewer_id: "viewer-1".into(),
                displays: vec![DisplayInfo {
                    id: 1,
                    index: 0,
                    name: "Built-in Retina Display".into(),
                    width: 2560,
                    height: 1440,
                    scale_factor: 2.0,
                    primary: true,
                }],
                active_display_index: 0,
                codec: VideoCodec::H264,
                hardware: true,
                width: 1920,
                height: 1080,
            },
            PluginControlMessage::DisplaysChanged {
                displays: vec![],
                active_display_index: 0,
            },
            PluginControlMessage::CursorState {
                x: 0.5,
                y: 0.5,
                visible: true,
                shape: CursorShape::PointingHand,
                image: None,
            },
            PluginControlMessage::Notice {
                code: NoticeCode::UipiBlocked,
                message: "Elevated window blocked input".into(),
            },
            PluginControlMessage::SessionStats {
                fps: 59.8,
                bitrate_bps: 4_200_000,
                estimated_bandwidth_bps: 5_000_000,
                width: 1920,
                height: 1080,
                rtt_ms: 24.5,
                min_rtt_ms: 18.0,
                queue_delay_ms: 6.5,
                decode_ms: 3.1,
                in_flight_frames: 2,
                in_flight_bytes: 32_768,
                dropped_frames: 1,
                keyframes_last_minute: 2,
                idr_reasons: IdrReasonCounts {
                    initial: 1,
                    reconfigure: 1,
                    viewer_request: 0,
                    post_encode_drop: 0,
                },
                timing: FrameTimingMetrics {
                    capture_to_encode_ms: 1.2,
                    encode_ms: 3.4,
                    encode_to_send_ms: 0.4,
                    send_ms: 0.8,
                },
                hardware: true,
                local_cursor: true,
            },
        ];

        for msg in &plugin_msgs {
            let encoded = encode_control_message(msg).unwrap();
            let mut d = ControlMessageDecoder::new();
            let out = d.push::<PluginControlMessage>(&encoded).unwrap();
            assert_eq!(out, vec![msg.clone()]);
        }
    }

    fn framed(body: &str) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(body.as_bytes());
        out
    }

    #[test]
    fn side_buttons_and_zoom_round_trip_on_the_control_stream() {
        for event in [
            r#"{"kind":"mouseButton","button":"back","action":"down"}"#,
            r#"{"kind":"mouseButton","button":"forward","action":"up","x":0.5,"y":0.2}"#,
            r#"{"kind":"zoom","phase":"begin","amount":0.0}"#,
            r#"{"kind":"zoom","phase":"change","amount":0.05,"x":0.25,"y":0.5}"#,
            r#"{"kind":"zoom","phase":"change","amount":-0.05}"#,
            r#"{"kind":"zoom","phase":"end","amount":0.0,"x":0.25,"y":0.5}"#,
        ] {
            let body = format!(r#"{{"type":"input","event":{event}}}"#);
            let decoded = ControlMessageDecoder::new()
                .push::<HostControlMessage>(&framed(&body))
                .unwrap();
            assert_eq!(
                serde_json::to_value(&decoded[0]).unwrap(),
                serde_json::from_str::<serde_json::Value>(&body).unwrap()
            );
        }
    }

    #[test]
    fn invalid_zoom_does_not_break_the_next_input() {
        let wire: Vec<u8> = [
            r#"{"type":"input","event":{"kind":"zoom","phase":"unknown","amount":0}}"#,
            r#"{"type":"input","event":{"kind":"zoom","phase":"change","amount":"0.05"}}"#,
            r#"{"type":"input","event":{"kind":"zoom","phase":"end","amount":0}}"#,
            r#"{"type":"input.releaseAll"}"#,
        ]
        .iter()
        .flat_map(|body| framed(body))
        .collect();
        let decoded = ControlMessageDecoder::new()
            .push_skipping::<HostControlMessage>(&wire, |kind, _| kind == "input")
            .unwrap();
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            serde_json::json!([
                {"type":"input","event":{"kind":"zoom","phase":"end","amount":0.0}},
                {"type":"input.releaseAll"}
            ])
        );
    }

    #[test]
    fn skips_messages_and_values_of_a_newer_host_and_keeps_those_around_them() {
        let wire: Vec<u8> = [
            r#"{"type":"video.requestKeyframe"}"#,
            r#"{"type":"clipboard.offer","formats":["text"]}"#,
            r#"{"type":"session.setQuality","quality":"cinema"}"#,
            r#"{"type":"input","event":{"kind":"pinch","scale":2}}"#,
            r#"{"type":"input.releaseAll","later":true}"#,
        ]
        .iter()
        .flat_map(|body| framed(body))
        .collect();

        for size in [1, 7, wire.len()] {
            let mut decoder = ControlMessageDecoder::new();
            let mut skipped = Vec::new();
            let mut decoded = Vec::new();
            for chunk in wire.chunks(size) {
                decoded.extend(
                    decoder
                        .push_skipping::<HostControlMessage>(chunk, |kind, reason| {
                            assert!(!reason.is_empty());
                            skipped.push(kind.to_string());
                            true
                        })
                        .expect("decode"),
                );
            }
            assert_eq!(
                decoded,
                vec![
                    HostControlMessage::VideoRequestKeyframe,
                    HostControlMessage::InputReleaseAll,
                ]
            );
            assert_eq!(skipped, ["clipboard.offer", "session.setQuality", "input"]);
        }
    }

    #[test]
    fn a_click_count_it_cannot_use_leaves_the_click() {
        let clicks_of = |field: &str| {
            let body = format!(
                r#"{{"type":"input","event":{{"kind":"mouseButton","button":"left","action":"down"{field}}}}}"#
            );
            let decoded = ControlMessageDecoder::new()
                .push::<HostControlMessage>(&framed(&body))
                .expect("decode");
            match decoded.as_slice() {
                [HostControlMessage::Input {
                    event: RemoteDesktopInputEvent::MouseButton { clicks, .. },
                }] => *clicks,
                other => panic!("{field}: {other:?}"),
            }
        };
        for clicks in 1..=9 {
            assert_eq!(clicks_of(&format!(r#","clicks":{clicks}"#)), Some(clicks));
        }
        assert_eq!(clicks_of(""), None);
        for value in ["0", "10", "-1", "300", "1.5", "null", "true", r#""2""#, "[2]", "{}"] {
            assert_eq!(clicks_of(&format!(r#","clicks":{value}"#)), None, "{value}");
        }
    }

    #[test]
    fn fails_on_what_may_not_be_skipped_and_what_is_no_message() {
        let unknown = framed(r#"{"type":"session.start","viewerId":"v","codec":"av9"}"#);
        let mut decoder = ControlMessageDecoder::new();
        assert!(matches!(
            decoder.push_skipping::<HostControlMessage>(&unknown, |kind, _| kind != "session.start"),
            Err(ControlDecodeError::InvalidJson(_))
        ));
        assert!(matches!(
            ControlMessageDecoder::new().push::<HostControlMessage>(&unknown),
            Err(ControlDecodeError::InvalidJson(_))
        ));
        for body in ["{", "[]", "{}", r#"{"type":4}"#] {
            assert!(
                matches!(
                    ControlMessageDecoder::new()
                        .push_skipping::<HostControlMessage>(&framed(body), |_, _| true),
                    Err(ControlDecodeError::InvalidJson(_))
                ),
                "{body}"
            );
        }
        assert_eq!(
            ControlMessageDecoder::new()
                .push_skipping::<HostControlMessage>(&[0, 0, 0, 0], |_, _| true),
            Err(ControlDecodeError::EmptyMessage)
        );
    }

    #[test]
    fn backwards_compatible_with_legacy_video_ack_and_session_start() {
        let legacy_ack: HostControlMessage =
            serde_json::from_str(r#"{"type":"video.ack","seq":7,"decodeMs":4.2}"#).unwrap();
        assert_eq!(
            legacy_ack,
            HostControlMessage::VideoAck {
                seq: 7,
                decode_ms: Some(4.2),
                recv_at_us: None,
                bytes: None,
            }
        );

        let minimal_ack: HostControlMessage =
            serde_json::from_str(r#"{"type":"video.ack","seq":8}"#).unwrap();
        assert_eq!(
            minimal_ack,
            HostControlMessage::VideoAck {
                seq: 8,
                decode_ms: None,
                recv_at_us: None,
                bytes: None,
            }
        );

        let legacy_start: HostControlMessage = serde_json::from_str(
            r#"{"type":"session.start","viewerId":"v-old","mode":"control","quality":"auto","codec":"h264","displayIndex":0,"mapPrimaryModifier":true}"#,
        )
        .unwrap();
        assert!(matches!(
            legacy_start,
            HostControlMessage::SessionStart {
                local_cursor: true,
                cursor_images: false,
                transport_hint: None,
                ..
            }
        ));

        // Verify camelCase field name (`transportHint`) and lowercase enum variants.
        for (hint, wire_val) in [
            (TransportHint::Direct, "direct"),
            (TransportHint::P2p, "p2p"),
            (TransportHint::Relay, "relay"),
        ] {
            let msg = HostControlMessage::SessionStart {
                viewer_id: "v-hint".into(),
                mode: SessionMode::Control,
                quality: QualityPreset::Auto,
                codec: VideoCodec::H264,
                display_index: 0,
                map_primary_modifier: true,
                local_cursor: true,
                cursor_images: false,
                transport_hint: Some(hint),
            };
            let json = serde_json::to_value(&msg).unwrap();
            assert_eq!(json["transportHint"], wire_val);
            let parsed: HostControlMessage = serde_json::from_value(json).unwrap();
            assert_eq!(parsed, msg);
        }

        // Omitting `transportHint` omits the JSON key when serialized with `None`.
        let no_hint_json = serde_json::to_value(&legacy_start).unwrap();
        assert!(no_hint_json.get("transportHint").is_none());
    }
}

#[test]
fn capture_notices_share_the_control_fifo_with_legacy_messages() {
    let mut decoder = ControlMessageDecoder::new();
    for body in [
        serde_json::json!({"type":"capture.paused","reason":"sleep"}),
        serde_json::json!({"type":"capture.resumed","seq":42,"locked":true}),
        serde_json::json!({
            "type":"capture.resumed","seq":44,"locked":false,"displayId":22,"displayIndex":0
        }),
    ] {
        let wire = encode_control_message(&body).unwrap();
        assert!(decoder
            .push::<PluginControlMessage>(&wire[..3])
            .unwrap()
            .is_empty());
        let notice = decoder
            .push::<PluginControlMessage>(&wire[3..])
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(serde_json::to_value(notice).unwrap(), body);
    }
}
