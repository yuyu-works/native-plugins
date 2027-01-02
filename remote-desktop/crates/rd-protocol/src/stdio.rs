//! Stdio JSON-line control messages exchanged between Yuyu Code host and the Tier 3 plugin.

use crate::control::{DisplayInfo, ModifierKey, PermissionsState};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Official Tier 3 plugin identifier.
pub const PLUGIN_ID: &str = "sh.kettu.remote-desktop";

/// Local stdio IPC protocol version supported by this binary.
pub const PLUGIN_PROTOCOL_VERSION: u32 = 4;

/// Oldest protocol version this binary still speaks. Raise it only when an older host cannot be
/// served at all; whatever can be done without is a capability instead.
pub const PLUGIN_MIN_PROTOCOL_VERSION: u32 = 4;

/// What this binary can do beyond protocol 4, as `rd.ready` reports it. A host sends nothing
/// outside protocol 4 that is not named here. Never rename or drop an entry.
pub const PLUGIN_CAPABILITIES: &[&str] = &[
    // Takes `input.releaseAll` on `rd/control`.
    "input.releaseAll",
    // Passes over `rd/control` messages it does not know instead of closing the channel.
    "control.skipUnknown",
    // Takes `clicks` on a `mouseButton` event: which click in a row it is.
    "input.clicks",
    // Sends custom cursor PNGs only after session.start opts in.
    "cursor.image",
    // Accepts bitrate and FPS updates on rd/control.
    "video.rate",
    // Accepts back and forward on mouseButton events.
    "input.sideButtons",
    // Only macOS can deliver native magnification gestures.
    #[cfg(target_os = "macos")]
    "input.zoom",
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    "screen.cover",
    // The host can open one shared rd/audio stream for system sound.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    "audio.capture",
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    "audio.mute",
    // Native Mac capture sends capture.paused and capture.resumed on rd/control.
    #[cfg(target_os = "macos")]
    "capture.pause",
];

/// Advertise only the features supported by the running OS and capture source.
pub fn ready_capabilities(
    cover_supported: bool,
    audio_supported: bool,
    capture_pause: bool,
) -> Vec<String> {
    PLUGIN_CAPABILITIES
        .iter()
        .copied()
        .filter(|&name| match name {
            "screen.cover" => cover_supported,
            "audio.capture" | "audio.mute" => audio_supported,
            "capture.pause" => capture_pause,
            _ => true,
        })
        .map(String::from)
        .collect()
}

/// Version compiled from workspace `Cargo.toml`, as `rd.ready` reports it: without the build number.
/// Yuyu Code sends no `input.releaseAll` to a binary that reports "1.1.2+2".
pub const PLUGIN_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR"),
    ".",
    env!("CARGO_PKG_VERSION_PATCH"),
);

/// Local Stream Bus connection details passed inside `kettu.handshake`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamBusHandshake {
    pub socket_path: String,
    pub token_hex: String,
    pub protocol_version: u32,
}

/// OS permission requested by the host via `rd.requestPermission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionKind {
    ScreenRecording,
    Accessibility,
}

/// Why the plugin ends right after the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartErrorCode {
    ProtocolUnsupported,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverClock {
    pub date: String,
    pub time: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverKey {
    pub code: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<ModifierKey>,
}

/// Each request replaces the previous settings for the entire machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverRequest {
    pub on: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<CoverClock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_rects: Vec<CoverRect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_keys: Vec<CoverKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_if_host_gone: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverState {
    pub ok: bool,
    pub displays: Vec<u32>,
    pub input_blocked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalInputKind {
    Move,
    Press,
}

/// Messages sent from the Yuyu Code Host on `stdin` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum HostStdioMessage {
    #[serde(rename = "kettu.handshake", rename_all = "camelCase")]
    KettuHandshake {
        protocol_version: u32,
        plugin_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_bus: Option<StreamBusHandshake>,
    },
    #[serde(rename = "rd.audio.mute")]
    RdAudioMute { on: bool },
    #[serde(rename = "rd.probe")]
    RdProbe { id: Value },
    #[serde(rename = "rd.cover")]
    RdCover {
        id: Value,
        #[serde(flatten)]
        request: CoverRequest,
    },
    #[serde(rename = "rd.requestPermission")]
    RdRequestPermission { id: Value, permission: PermissionKind },
    #[serde(rename = "rd.disconnectAll")]
    RdDisconnectAll,
    #[serde(rename = "quit")]
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MuteState {
    Off,
    On,
    Local,
    Unsupported,
}

/// Messages emitted by the plugin on `stdout` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PluginStdioMessage {
    #[serde(rename = "rd.audio.mute.state")]
    RdAudioMuteState { state: MuteState },
    #[serde(rename = "rd.cover.result", rename_all = "camelCase")]
    RdCoverResult {
        id: Value,
        #[serde(flatten)]
        state: CoverState,
        image_failed: bool,
    },
    #[serde(rename = "rd.cover.state")]
    RdCoverState {
        #[serde(flatten)]
        state: CoverState,
    },
    #[serde(rename = "rd.localInput")]
    RdLocalInput { kind: LocalInputKind },
    #[serde(rename = "rd.ready", rename_all = "camelCase")]
    RdReady {
        version: String,
        /// The version the host asked for, which both sides speak from here on.
        protocol_version: u32,
        capabilities: Vec<String>,
        platform: String,
        hardware_encoder: bool,
        permissions: PermissionsState,
        displays: Vec<DisplayInfo>,
    },
    #[serde(rename = "rd.state", rename_all = "camelCase")]
    RdState {
        permissions: PermissionsState,
        displays: Vec<DisplayInfo>,
        hardware_encoder: bool,
    },
    #[serde(rename = "rd.probe.result", rename_all = "camelCase")]
    RdProbeResult {
        id: Value,
        permissions: PermissionsState,
        displays: Vec<DisplayInfo>,
        hardware_encoder: bool,
    },
    #[serde(rename = "rd.requestPermission.result", rename_all = "camelCase")]
    RdRequestPermissionResult {
        id: Value,
        ok: bool,
        permissions: PermissionsState,
    },
    /// Sent instead of `rd.ready`, right before the process ends.
    #[serde(rename = "rd.error", rename_all = "camelCase")]
    RdError {
        code: StartErrorCode,
        /// The protocol versions this binary speaks.
        min: u32,
        max: u32,
    },
}

impl PluginStdioMessage {
    /// The answer to a handshake whose protocol version this binary does not speak.
    pub fn refusal(protocol_version: u32) -> Option<Self> {
        let spoken = PLUGIN_MIN_PROTOCOL_VERSION..=PLUGIN_PROTOCOL_VERSION;
        (!spoken.contains(&protocol_version)).then_some(Self::RdError {
            code: StartErrorCode::ProtocolUnsupported,
            min: *spoken.start(),
            max: *spoken.end(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_accepts_only_boolean_requests() {
        let parse = serde_json::from_str::<HostStdioMessage>;
        assert!(parse(r#"{"type":"rd.audio.mute","on":true}"#).is_ok());
        assert!(parse(r#"{"type":"rd.audio.mute","on":"false"}"#).is_err());
    }

    #[test]
    fn ready_gates_cover_audio_and_capture_pause_independently() {
        let desktop = cfg!(any(target_os = "macos", target_os = "windows"));
        let mac = cfg!(target_os = "macos");
        for cover in [false, true] {
            for audio in [false, true] {
                for pause in [false, true] {
                    let caps = ready_capabilities(cover, audio, pause);
                    let has = |name: &str| caps.iter().any(|cap| cap == name);
                    assert_eq!(has("screen.cover"), desktop && cover);
                    assert_eq!(has("audio.capture"), desktop && audio);
                    assert_eq!(has("audio.mute"), desktop && audio);
                    assert_eq!(has("capture.pause"), mac && pause);
                    assert!(has("video.rate"));
                }
            }
        }
        assert_eq!(ready_capabilities(true, true, true), PLUGIN_CAPABILITIES);
    }

    #[test]
    fn screen_cover_messages_round_trip() {
        use serde_json::json;
        for wire in [
            json!({"type":"rd.cover","id":7,"on":true,"image":"/cover.jpg",
                "clock":{"date":"12月28日 周一","time":"12:46"},"hint":"点一下结束预览",
                "passRects":[{"x":-560.5,"y":0.0,"width":320.0,"height":44.0}],
                "passKeys":[{"code":"Period","modifiers":["ctrl","alt","meta"]}],
                "lockIfHostGone":true}),
            json!({"type":"rd.cover","id":"off","on":false}),
            json!({"type":"rd.cover","id":8,"on":true}),
        ] {
            let mut newer = wire.clone();
            newer["future"] = json!(true);
            if let Some(clock) = newer.get_mut("clock") {
                clock["extra"] = json!(0);
            }
            let msg: HostStdioMessage = serde_json::from_value(newer).unwrap();
            assert_eq!(serde_json::to_value(msg).unwrap(), wire);
        }
        for wire in [
            json!({"type":"rd.cover.result","id":7,"ok":true,"displays":[1,5],
                "inputBlocked":true,"imageFailed":false}),
            json!({"type":"rd.cover.state","ok":false,"displays":[1],"inputBlocked":true}),
            json!({"type":"rd.localInput","kind":"press"}),
            json!({"type":"rd.localInput","kind":"move"}),
        ] {
            let mut newer = wire.clone();
            newer["extra"] = json!(null);
            let msg: PluginStdioMessage = serde_json::from_value(newer).unwrap();
            assert_eq!(serde_json::to_value(msg).unwrap(), wire);
        }
        assert_eq!(
            PLUGIN_CAPABILITIES.contains(&"screen.cover"),
            cfg!(any(target_os = "macos", target_os = "windows"))
        );
    }

    #[test]
    fn parses_kettu_handshake_and_requests() {
        let raw = r#"{"type":"kettu.handshake","protocolVersion":4,"pluginId":"sh.kettu.remote-desktop","streamBus":{"socketPath":"/tmp/test.sock","tokenHex":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","protocolVersion":1}}"#;
        let msg: HostStdioMessage = serde_json::from_str(raw).expect("parse handshake");
        match msg {
            HostStdioMessage::KettuHandshake {
                protocol_version,
                plugin_id,
                stream_bus,
            } => {
                assert_eq!(protocol_version, 4);
                assert_eq!(plugin_id, PLUGIN_ID);
                let sb = stream_bus.expect("streamBus");
                assert_eq!(sb.socket_path, "/tmp/test.sock");
                assert_eq!(sb.protocol_version, 1);
            }
            _ => panic!("unexpected variant"),
        }

        let probe: HostStdioMessage =
            serde_json::from_str(r#"{"type":"rd.probe","id":1}"#).unwrap();
        assert_eq!(probe, HostStdioMessage::RdProbe { id: serde_json::json!(1) });

        let perm: HostStdioMessage =
            serde_json::from_str(r#"{"type":"rd.requestPermission","id":2,"permission":"screenRecording"}"#)
                .unwrap();
        assert_eq!(
            perm,
            HostStdioMessage::RdRequestPermission {
                id: serde_json::json!(2),
                permission: PermissionKind::ScreenRecording,
            }
        );

        let quit: HostStdioMessage = serde_json::from_str(r#"{"type":"quit"}"#).unwrap();
        assert_eq!(quit, HostStdioMessage::Quit);
    }

    #[test]
    fn passes_over_handshake_fields_of_a_newer_host() {
        let raw = r#"{"type":"kettu.handshake","protocolVersion":4,"pluginId":"sh.kettu.remote-desktop","app":{"name":"yuyu-code","version":"9.0.0"},"capabilities":["input.releaseAll"]}"#;
        assert_eq!(
            serde_json::from_str::<HostStdioMessage>(raw).expect("parse handshake"),
            HostStdioMessage::KettuHandshake {
                protocol_version: 4,
                plugin_id: PLUGIN_ID.into(),
                stream_bus: None,
            }
        );
    }

    #[test]
    fn names_the_versions_it_speaks_when_it_refuses_a_protocol() {
        assert_eq!(PluginStdioMessage::refusal(PLUGIN_PROTOCOL_VERSION), None);
        assert_eq!(PluginStdioMessage::refusal(PLUGIN_MIN_PROTOCOL_VERSION), None);
        for version in [PLUGIN_MIN_PROTOCOL_VERSION - 1, PLUGIN_PROTOCOL_VERSION + 1] {
            let refusal = PluginStdioMessage::refusal(version).expect("refused");
            assert_eq!(
                serde_json::to_value(&refusal).unwrap(),
                serde_json::json!({
                    "type": "rd.error",
                    "code": "protocol_unsupported",
                    "min": PLUGIN_MIN_PROTOCOL_VERSION,
                    "max": PLUGIN_PROTOCOL_VERSION,
                })
            );
        }
    }

    #[test]
    fn serializes_ready_message_with_camel_case_fields() {
        let ready = PluginStdioMessage::RdReady {
            version: PLUGIN_VERSION.to_string(),
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            capabilities: PLUGIN_CAPABILITIES.iter().copied().map(String::from).collect(),
            platform: "darwin".to_string(),
            hardware_encoder: true,
            permissions: PermissionsState {
                screen_recording: true,
                accessibility: false,
            },
            displays: vec![],
        };
        let v = serde_json::to_value(&ready).unwrap();
        assert_eq!(v["type"], "rd.ready");
        assert_eq!(
            v["version"],
            env!("CARGO_PKG_VERSION").split('+').next().unwrap()
        );
        assert_eq!(v["protocolVersion"], 4);
        let mut expected = vec![
            "input.releaseAll", "control.skipUnknown", "input.clicks", "cursor.image", "video.rate",
            "input.sideButtons",
        ];
        if cfg!(target_os = "macos") {
            expected.push("input.zoom");
        }
        if cfg!(any(target_os = "macos", target_os = "windows")) {
            expected.push("screen.cover");
            expected.push("audio.capture");
            expected.push("audio.mute");
        }
        if cfg!(target_os = "macos") {
            expected.push("capture.pause");
        }
        assert_eq!(v["capabilities"], serde_json::json!(expected));
        assert_eq!(v["hardwareEncoder"], true);
        assert_eq!(v["permissions"]["screenRecording"], true);
        assert_eq!(v["permissions"]["accessibility"], false);
    }
}
