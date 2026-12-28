//! Streamer frames come off the network: decoding one, and its payloads,
//! must never panic, whatever arrives.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rustyschwab_types::streaming::StreamMessage;

fuzz_target!(|data: &[u8]| {
    let Ok(message) = serde_json::from_slice::<StreamMessage>(data) else {
        return;
    };
    match message {
        StreamMessage::Data(frame) => {
            for item in &frame.data {
                let _ = item.decode();
                let table = item
                    .service()
                    .map_or(&[][..], rustyschwab_types::streaming::StreamService::fields);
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
});
