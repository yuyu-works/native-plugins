//! Stdio JSON-line control messages exchanged between Yuyu Code host and the Tier 3 plugin.

use crate::control::{DisplayInfo, PermissionsState};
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
];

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
    #[serde(rename = "rd.probe")]
    RdProbe { id: Value },
    #[serde(rename = "rd.requestPermission")]
    RdRequestPermission { id: Value, permission: PermissionKind },
    #[serde(rename = "rd.disconnectAll")]
    RdDisconnectAll,
    #[serde(rename = "quit")]
    Quit,
}

/// Messages emitted by the plugin on `stdout` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum PluginStdioMessage {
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
        assert_eq!(v["capabilities"], serde_json::json!(expected));
        assert_eq!(v["hardwareEncoder"], true);
        assert_eq!(v["permissions"]["screenRecording"], true);
        assert_eq!(v["permissions"]["accessibility"], false);
    }
}
