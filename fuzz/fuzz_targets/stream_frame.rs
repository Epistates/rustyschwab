//! Streamer frames come off the network: decoding one via both `StreamMessage`
//! and `StreamFrame::into_messages()`, and its payloads, must never panic,
//! whatever arrives.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rustyschwab_types::streaming::{StreamFrame, StreamMessage, StreamService};

fn exercise_message(message: StreamMessage) {
    match message {
        StreamMessage::Data(frame) => {
            for item in &frame.data {
                let _ = item.decode();
                let table = item.service().map_or(&[][..], StreamService::fields);
                for content in item.content.iter().cloned() {
                    let _ = content.into_named_value(table);
                }
            }
        }
        StreamMessage::Response(response) => {
            for item in &response.response {
                let _ = (
                    item.service.len(),
                    item.command.len(),
                    item.requestid.len(),
                    item.content.code,
                    item.content.msg.len(),
                );
            }
        }
        StreamMessage::Notify(notify) => {
            let _ = format!("{notify:?}");
        }
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    if let Ok(message) = serde_json::from_slice::<StreamMessage>(data) {
        exercise_message(message);
    }
    if let Ok(frame) = serde_json::from_slice::<StreamFrame>(data) {
        for message in frame.into_messages() {
            exercise_message(message);
        }
    }
});
