//! Wire protocol types and binary framing for `sh.kettu.remote-desktop`.

pub mod avcc;
pub mod control;
pub mod stdio;
pub mod video;

pub use avcc::{
    annex_b_to_avcc_sample, avcc_codec_string, avcc_to_annex_b, build_avcc_config,
    build_avcc_config_multi, nal_unit_type, parse_avcc_config, split_annex_b_nals,
    AnnexBConversion, AvccConfig, AvccError, NAL_AUD, NAL_IDR, NAL_NON_IDR, NAL_PPS, NAL_SEI,
    NAL_SPS,
};
pub use control::{
    encode_control_message, encode_control_message_bytes, ControlDecodeError,
    ControlMessageDecoder, CursorShape, DisplayInfo, FrameTimingMetrics, HostControlMessage,
    IdrReasonCounts, KeyAction, ModifierKey, MouseButton, MouseButtonAction, NoticeCode,
    PermissionsState, PluginControlMessage, QualityPreset, RemoteDesktopInputEvent, SessionMode,
    TransportHint, VideoCodec, ZoomPhase, CONTROL_HEADER_BYTES, MAX_CONTROL_MESSAGE_BYTES,
};
pub use stdio::{
    HostStdioMessage, PermissionKind, PluginStdioMessage, StartErrorCode, StreamBusHandshake,
    PLUGIN_CAPABILITIES, PLUGIN_ID, PLUGIN_MIN_PROTOCOL_VERSION, PLUGIN_PROTOCOL_VERSION,
    PLUGIN_VERSION,
};
pub use video::{
    decode_video_header, encode_video_header, encode_video_packet, encode_video_packet_bytes,
    FrameKind, VideoFrameHeader, VideoPacket, VideoPacketDecoder, VideoProtocolError,
    FLAG_CURSOR_INCLUDED, FLAG_HARDWARE_ENCODED, MAX_DISPLAY_INDEX, MAX_VIDEO_PAYLOAD_BYTES,
    VIDEO_HEADER_BYTES, VIDEO_PROTOCOL_VERSION,
};
