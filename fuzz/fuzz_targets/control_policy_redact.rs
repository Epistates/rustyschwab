//! Control-plane policy, redaction, approval rendering, dispatch parsing, and
//! terminal sanitization invariants.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rustyschwab_control::{
    approvals,
    dispatch::{Dispatch, check_rationale},
    policy::{
        PrincipalPolicy, approval_wait, exposure, intent_digest, order_request, validate_policies,
    },
    redact, text,
};
use serde_json::Value;

fn assert_no_drop_fields(value: &Value) {
    match value {
        Value::Object(map) => {
            for field in redact::DROP_FIELDS {
                assert!(
                    !map.contains_key(*field),
                    "redacted payload still contains dropped field {field}"
                );
            }
            for inner in map.values() {
                assert_no_drop_fields(inner);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_drop_fields(item);
            }
        }
        _ => {}
    }
}

fn is_bidi_or_zero_width(c: char) -> bool {
    matches!(
        c as u32,
        0x061C
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x2069
            | 0xFEFF
    )
}

fn assert_no_hidden_or_control(output: &str, label: &str) {
    for c in output.chars() {
        assert!(
            !c.is_control() && !is_bidi_or_zero_width(c),
            "{label} left unsafe char U+{:04X}",
            c as u32
        );
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    match selector % 5 {
        0 => {
            if let Ok(policy) = serde_json::from_slice::<PrincipalPolicy>(payload) {
                let _ = policy.validate();
                let _ = validate_policies(std::slice::from_ref(&policy), false);
                let _ = validate_policies(std::slice::from_ref(&policy), true);
                let args = serde_json::json!({"account_hash": "A", "order": {}});
                let _ = policy.review("place_order", &args);
                let _ = intent_digest("place_order", &args);
                let _ = approval_wait(&args);
            } else if let Ok(args) = serde_json::from_slice::<Value>(payload)
                && let Ok(order) = order_request(&args)
            {
                let _ = exposure(&order, &Default::default());
            }
        }
        1 => {
            if let Ok(mut value) = serde_json::from_slice::<Value>(payload) {
                redact::apply(&mut value);
                assert_no_drop_fields(&value);
            }
        }
        2 => {
            if let Ok(mut value) = serde_json::from_slice::<Value>(payload) {
                let mut acct = value.clone();
                redact::apply_stream_content("ACCT_ACTIVITY", &mut acct);
                assert_no_drop_fields(&acct);
                redact::apply_stream_content("LEVELONE_EQUITIES", &mut value);
                assert_no_drop_fields(&value);
            }
        }
        3 => {
            if let Ok(s) = std::str::from_utf8(payload) {
                assert_no_hidden_or_control(&approvals::shown(s), "approvals::shown");
                assert_no_hidden_or_control(&text::sanitize(s), "text::sanitize");
            }
            if let Ok(value) = serde_json::from_slice::<Value>(payload) {
                for tool in ["place_order", "replace_order", "cancel_order"] {
                    let line = approvals::describe(tool, &value);
                    assert_no_hidden_or_control(&line, "approvals::describe");
                }
            }
        }
        _ => {
            if let Ok(s) = std::str::from_utf8(payload) {
                if let Some(parsed) = Dispatch::parse(s) {
                    assert_eq!(Dispatch::parse(&parsed.evidence()), Some(parsed));
                }
                let _ = check_rationale(Some(s));
                let _ = redact::mask_accounts_in_text(s);
            }
        }
    }
});
