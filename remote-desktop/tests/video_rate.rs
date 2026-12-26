use rd_protocol::{encode_control_message, ControlMessageDecoder, HostControlMessage};
use serde_json::json;
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn binary_advertises_video_rate_on_protocol_four() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yuyu-remote-desktop"))
        .arg("--synthetic-test-source")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "type":"kettu.handshake", "protocolVersion":4, "pluginId":rd_protocol::PLUGIN_ID
        })
    )
    .unwrap();
    writeln!(input, "{}", json!({"type":"quit"})).unwrap();
    drop(input);
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    let ready: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(ready["type"], "rd.ready");
    assert_eq!(ready["protocolVersion"], 4);
    let capabilities = ready["capabilities"].as_array().unwrap();
    for name in [
        "input.releaseAll",
        "control.skipUnknown",
        "input.clicks",
        "cursor.image",
        "video.rate",
    ] {
        assert!(capabilities.contains(&json!(name)), "missing {name}");
    }
}

#[test]
fn rate_messages_round_trip_without_changing_the_wire_keys() {
    for wire in [
        json!({"type":"video.rate", "bitrateBps":3200000, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":1000000, "fps":0}),
        json!({"type":"video.rate"}),
    ] {
        let msg: HostControlMessage = serde_json::from_value(wire.clone()).unwrap();
        let bytes = encode_control_message(&msg).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes[4..]).unwrap(),
            wire
        );
    }
}

#[test]
fn malformed_rates_and_unknown_commands_leave_the_last_valid_rate_in_force() {
    let set = json!({"type":"video.rate", "bitrateBps":3200000, "fps":30});
    let key = json!({"type":"video.requestKeyframe"});
    let messages = [
        set.clone(),
        json!({"type":"video.rate", "bitrateBps":200000}),
        json!({"type":"video.rate", "fps":0}),
        json!({"type":"video.rate", "bitrateBps":-1, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":1000000, "fps":-1}),
        json!({"type":"video.rate", "bitrateBps":1.5, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":1000000, "fps":3.5}),
        json!({"type":"video.rate", "bitrateBps":null, "fps":null}),
        json!({"type":"video.rate", "bitrateBps":"1000000", "fps":24}),
        json!({"type":"video.future"}),
        key.clone(),
    ];
    let mut decoder = ControlMessageDecoder::new();
    let wire: Vec<_> = messages
        .iter()
        .flat_map(|m| encode_control_message(m).unwrap())
        .collect();
    let parsed: Vec<HostControlMessage> = decoder
        .push_skipping(&wire, |kind, _| kind != "session.start")
        .unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), json!([set, key]));
}

#[test]
fn extended_video_rates_ignore_only_unknown_fields() {
    let messages = [
        json!({"type":"video.rate", "bitrateBps":3200000, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":3200000, "fps":0}),
        json!({"type":"video.rate"}),
        json!({"type":"video.rate", "bitrateBps":200000}),
        json!({"type":"video.rate", "fps":0}),
        json!({"type":"video.rate", "bitrateBps":-1, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":200000, "fps":1.5}),
        json!({"type":"video.rate", "bitrateBps":200000, "fps":"30"}),
        json!({"type":"video.rate", "bitrateBps":null, "fps":null}),
        json!({"type":"video.rate", "bitrateBps":null}),
        json!({"type":"video.rate", "fps":null}),
        json!({"type":"video.rate", "bitrateBps":4294967296_u64, "fps":30}),
        json!({"type":"video.rate", "bitrateBps":200000, "fps":4294967296_u64}),
    ];
    let mut wire = Vec::new();
    for mut message in messages {
        message["future"] = json!(1);
        wire.extend(encode_control_message(&message).unwrap());
    }
    wire.extend(encode_control_message(&HostControlMessage::VideoRequestKeyframe).unwrap());
    let parsed = ControlMessageDecoder::new()
        .push_skipping::<HostControlMessage>(&wire, |kind, _| kind == "video.rate")
        .unwrap();
    assert_eq!(
        serde_json::to_value(parsed).unwrap(),
        json!([
            {"type":"video.rate", "bitrateBps":3200000, "fps":30},
            {"type":"video.rate", "bitrateBps":3200000, "fps":0},
            {"type":"video.rate"},
            {"type":"video.requestKeyframe"}
        ])
    );
}
