use rustyschwab::{
    audit_delivery::{AuditAcknowledgement, AuditBatch, audit_digest},
    execution::OrderJournal,
};
use std::sync::{Arc, Mutex};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method},
};
#[tokio::test]
async fn wrong_ack_never_advances_cursor_and_retry_reuses_exact_batch() {
    let dir = tempfile::tempdir().unwrap();
    let journal = OrderJournal::new(dir.path().join("audit.json"));
    journal
        .begin("A", "place_order", serde_json::json!({"tag":"one"}))
        .await
        .unwrap();
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let bodies = seen.clone();
    Mock::given(method("POST"))
        .and(header(
            "authorization",
            "Bearer synthetic-audit-credential-00000000",
        ))
        .respond_with(move |r: &wiremock::Request| {
            let batch: AuditBatch = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(audit_digest(&batch).unwrap(), batch.batch_sha256);
            let mut seen = bodies.lock().unwrap();
            seen.push(r.body.clone());
            ResponseTemplate::new(200).set_body_json(AuditAcknowledgement {
                stream_id: batch.stream_id,
                through_sequence: batch.events.last().unwrap().sequence,
                batch_sha256: if seen.len() == 1 {
                    "wrong".into()
                } else {
                    batch.batch_sha256
                },
            })
        })
        .expect(2)
        .mount(&server)
        .await;
    let token = || secrecy::SecretString::from("synthetic-audit-credential-00000000".to_owned());
    assert!(
        journal
            .deliver_audit("archive", &server.uri(), token(), 100)
            .await
            .is_err()
    );
    assert!(
        journal
            .deliver_audit("archive", &server.uri(), token(), 100)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        journal
            .deliver_audit("archive", &server.uri(), token(), 100)
            .await
            .unwrap()
            .is_none()
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], seen[1]);
    }
    server.verify().await;
}

#[tokio::test]
async fn deliver_audit_rejects_zero_limit_pins_pending_batch_and_detects_tampering() {
    let dir = tempfile::tempdir().unwrap();
    let journal = OrderJournal::new(dir.path().join("pin.json"));
    journal
        .record_event("note", "one", serde_json::json!({"n": 1}))
        .await
        .unwrap();
    let token = || secrecy::SecretString::from("synthetic-audit-credential-00000000".to_owned());
    let server = MockServer::start().await;
    assert!(matches!(
        journal
            .deliver_audit("archive", &server.uri(), token(), 0)
            .await,
        Err(rustyschwab::Error::InvalidParameter(_))
    ));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let bodies = seen.clone();
    Mock::given(method("POST"))
        .respond_with(move |r: &wiremock::Request| {
            let batch: AuditBatch = serde_json::from_slice(&r.body).unwrap();
            let mut seen = bodies.lock().unwrap();
            seen.push(batch.clone());
            ResponseTemplate::new(200).set_body_json(AuditAcknowledgement {
                stream_id: batch.stream_id,
                through_sequence: batch.events.last().unwrap().sequence,
                batch_sha256: if seen.len() == 1 {
                    "bad".into()
                } else {
                    batch.batch_sha256
                },
            })
        })
        .expect(2)
        .mount(&server)
        .await;

    // First send persists pending batch [1..=1], then fails on bad ACK.
    assert!(
        journal
            .deliver_audit("archive", &server.uri(), token(), 1)
            .await
            .is_err()
    );
    // Append a second row and retry with a larger limit; must still replay exact [1..=1].
    journal
        .record_event("note", "two", serde_json::json!({"n": 2}))
        .await
        .unwrap();
    let ack = journal
        .deliver_audit("archive", &server.uri(), token(), 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ack.through_sequence, 1);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].events.len(), 1);
        assert_eq!(seen[1].events.len(), 1);
        assert_eq!(seen[0].batch_sha256, seen[1].batch_sha256);
    }
    server.verify().await;

    // Tamper with a row inside a pending batch and confirm retry fails closed.
    let tamper_server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&tamper_server)
        .await;
    assert!(
        journal
            .deliver_audit("tamper-sink", &tamper_server.uri(), token(), 10)
            .await
            .is_err()
    );
    rusqlite::Connection::open(journal.database().path())
        .unwrap()
        .execute(
            "UPDATE audit SET payload='{\"n\":999}' WHERE sequence=1",
            [],
        )
        .unwrap();
    let err = journal
        .deliver_audit("tamper-sink", &tamper_server.uri(), token(), 10)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("digest"), "{err}");
    tamper_server.verify().await;
}

#[test]
fn audit_digest_uses_domain_separation_prefix() {
    use sha2::{Digest, Sha256};
    let batch = AuditBatch {
        stream_id: "s".into(),
        after_sequence: 0,
        previous_digest: String::new(),
        events: vec![],
        batch_sha256: String::new(),
    };
    let canonical = serde_json::to_vec(&rustyschwab::utils::canonical_json(
        &serde_json::to_value(&batch).unwrap(),
    ))
    .unwrap();
    let raw_sha: String = Sha256::digest(&canonical)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut prefixed = Sha256::new();
    prefixed.update(b"rustyschwab.audit_batch.v1\0");
    prefixed.update(&canonical);
    let expected: String = prefixed
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let actual = audit_digest(&batch).unwrap();
    assert_eq!(actual, expected);
    assert_ne!(actual, raw_sha);
}
