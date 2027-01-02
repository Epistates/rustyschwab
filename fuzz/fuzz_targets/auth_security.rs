//! Security-critical SDK parsing and verification paths: token deserialization
//! and Debug redaction, AEAD token envelope parsing, audit hash-chain
//! verification over arbitrary SQLite rows, and canonical JSON/masking helpers.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rusqlite::Connection;
use rustyschwab::audit_chain;
use rustyschwab::auth::TokenSet;
use rustyschwab::error::ApiError;
use rustyschwab::security::EncryptedToken;
use rustyschwab::utils::{canonical_json, mask_account};

const TEST_KEY: [u8; 32] = [0x42; 32];

fn check_token_set(payload: &[u8]) {
    let Ok(tokens) = serde_json::from_slice::<TokenSet>(payload) else {
        return;
    };
    let _ = tokens.is_valid();
    let debug = format!("{tokens:?}");
    if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(payload) {
        for field in ["access_token", "refresh_token", "id_token"] {
            if let Some(secret) = raw.get(field).and_then(serde_json::Value::as_str)
                && secret.len() >= 8
            {
                assert!(!debug.contains(secret), "TokenSet Debug leaked {field}");
            }
        }
    }
}

fn check_encrypted_token(payload: &[u8]) {
    if let Ok(envelope) = serde_json::from_slice::<EncryptedToken>(payload) {
        let _ = envelope.decrypt(&TEST_KEY);
    }
}

fn check_audit_chain(payload: &[u8]) {
    let Ok(mut conn) = Connection::open_in_memory() else {
        return;
    };
    conn.execute_batch(
        "CREATE TABLE audit (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            at INTEGER NOT NULL,
            kind TEXT NOT NULL,
            subject TEXT NOT NULL,
            payload TEXT NOT NULL,
            prev_hash TEXT NOT NULL,
            hash TEXT NOT NULL
        );
        CREATE TABLE audit_anchor (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            sequence INTEGER NOT NULL,
            hash TEXT NOT NULL
        );",
    )
    .expect("create in-memory audit schema");

    if let Ok(rows) = serde_json::from_slice::<Vec<serde_json::Value>>(payload) {
        for row in rows.into_iter().take(32) {
            let seq = row.get("sequence").and_then(|v| v.as_i64()).unwrap_or(1);
            let at = row.get("at").and_then(|v| v.as_i64()).unwrap_or(0);
            let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("event");
            let subject = row.get("subject").and_then(|v| v.as_str()).unwrap_or("s");
            let body = row.get("payload").and_then(|v| v.as_str()).unwrap_or("{}");
            let prev = row
                .get("prev_hash")
                .and_then(|v| v.as_str())
                .unwrap_or(audit_chain::GENESIS_HASH);
            let hash = row.get("hash").and_then(|v| v.as_str()).unwrap_or("");
            let _ = conn.execute(
                "INSERT INTO audit(sequence,at,kind,subject,payload,prev_hash,hash)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
                rusqlite::params![seq, at, kind, subject, body, prev, hash],
            );
        }
    }
    let _ = audit_chain::verify_connection(&mut conn);
}

fn check_utils(payload: &[u8]) {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) {
        let once = canonical_json(&value);
        let twice = canonical_json(&once);
        assert_eq!(once, twice, "canonical_json must be idempotent");
    }
    if let Ok(text) = std::str::from_utf8(payload) {
        let _ = mask_account(text);
    }
    let _ = serde_json::from_slice::<ApiError>(payload);
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    match selector % 4 {
        0 => check_token_set(payload),
        1 => check_encrypted_token(payload),
        2 => check_audit_chain(payload),
        _ => check_utils(payload),
    }
});
