//! Acknowledged, replay-safe delivery to an organization's immutable audit sink.
use crate::{
    error::{Error, Result},
    execution::{AuditEvent, OrderJournal},
    remote::RemoteBackend,
    storage::{meta, sql},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

const AUDIT_STREAM_ID_KEY: &str = "audit_stream_id";
/// Domain-separation tag for [`audit_digest`].
const AUDIT_BATCH_DOMAIN: &[u8] = b"rustyschwab.audit_batch.v1\0";

type SinkLockMap = parking_lot::Mutex<HashMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>>;

static SINK_LOCKS: LazyLock<SinkLockMap> = LazyLock::new(Default::default);

fn sink_lock(db_path: &std::path::Path, sink_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    SINK_LOCKS
        .lock()
        .entry((db_path.to_path_buf(), sink_id.to_owned()))
        .or_default()
        .clone()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditBatch {
    pub stream_id: String,
    pub after_sequence: i64,
    pub previous_digest: String,
    pub events: Vec<AuditEvent>,
    pub batch_sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AuditAcknowledgement {
    pub stream_id: String,
    pub through_sequence: i64,
    pub batch_sha256: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
    through: i64,
    digest: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct PendingBatch {
    through_sequence: i64,
    batch_sha256: String,
}
impl OrderJournal {
    /// Send one bounded batch; advance the cursor only after an exact durable ack.
    /// The sink must deduplicate by stream/sequence/digest and enforce append-only
    /// retention. A restored/forked history must be rejected by the sink.
    ///
    /// Delivery is serialized per `(database, sink_id)` and persists a durable
    /// pending batch marker before sending so retries always replay the exact
    /// pinned sequence range and digest even if new audit rows arrive or a
    /// different `limit` is passed.
    pub async fn deliver_audit(
        &self,
        sink_id: &str,
        endpoint: &str,
        token: secrecy::SecretString,
        limit: u32,
    ) -> Result<Option<AuditAcknowledgement>> {
        if sink_id.trim().is_empty() || sink_id.len() > 128 {
            return Err(Error::InvalidParameter(
                "Stable audit sink ID required".into(),
            ));
        }
        if limit == 0 {
            return Err(Error::InvalidParameter(
                "Audit delivery limit must be between 1 and 1000".into(),
            ));
        }
        let sink = RemoteBackend::new(endpoint, token)?;
        let lock = sink_lock(self.database().path(), sink_id);
        let _delivery_guard = lock.lock().await;
        let key = format!("audit_delivery:{sink_id}");
        let pending_key = format!("{key}:pending");
        let get_key = key.clone();
        let get_pending_key = pending_key.clone();
        let endpoint = endpoint.to_owned();
        let bounded_limit = limit.min(1000);
        let pinned = self
            .database()
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let missing = || Error::Storage("Audit delivery metadata is missing".into());
                meta::insert_if_new(&tx, AUDIT_STREAM_ID_KEY, &uuid::Uuid::new_v4().to_string())?;
                let stream = meta::get(&tx, AUDIT_STREAM_ID_KEY)?.ok_or_else(missing)?;
                let pin = format!("{get_key}:endpoint");
                meta::insert_if_new(&tx, &pin, &endpoint)?;
                if meta::get(&tx, &pin)?.ok_or_else(missing)? != endpoint {
                    return Err(Error::Config(
                        "Audit sink ID is pinned to another endpoint".into(),
                    ));
                }
                let cursor: Cursor = meta::get_json(&tx, &get_key)?.unwrap_or_default();
                let (pending, batch) = match meta::get_json::<PendingBatch>(&tx, &get_pending_key)?
                {
                    Some(existing) => {
                        if existing.through_sequence <= cursor.through {
                            return Err(Error::Storage(
                                "Pending audit batch frontier does not follow cursor".into(),
                            ));
                        }
                        let events = crate::execution::query_audit_range(
                            &tx,
                            cursor.through,
                            existing.through_sequence,
                        )?;
                        if events.is_empty()
                            || events.last().map(|e| e.sequence) != Some(existing.through_sequence)
                        {
                            return Err(Error::Storage(
                                "Pending audit batch rows are missing from the audit table".into(),
                            ));
                        }
                        let mut batch = AuditBatch {
                            stream_id: stream.clone(),
                            after_sequence: cursor.through,
                            previous_digest: cursor.digest.clone(),
                            events,
                            batch_sha256: String::new(),
                        };
                        batch.batch_sha256 = audit_digest(&batch)?;
                        if batch.batch_sha256 != existing.batch_sha256 {
                            return Err(Error::Storage(
                                "Pending audit batch digest no longer matches audit rows".into(),
                            ));
                        }
                        (existing, batch)
                    }
                    None => {
                        let events =
                            crate::execution::query_audit_page(&tx, cursor.through, bounded_limit)?;
                        if events.is_empty() {
                            tx.commit().map_err(sql)?;
                            return Ok(None);
                        }
                        let last = events.last().unwrap().sequence;
                        let mut batch = AuditBatch {
                            stream_id: stream.clone(),
                            after_sequence: cursor.through,
                            previous_digest: cursor.digest.clone(),
                            events,
                            batch_sha256: String::new(),
                        };
                        batch.batch_sha256 = audit_digest(&batch)?;
                        let pending = PendingBatch {
                            through_sequence: last,
                            batch_sha256: batch.batch_sha256.clone(),
                        };
                        meta::put_json(&tx, &get_pending_key, &pending)?;
                        (pending, batch)
                    }
                };
                tx.commit().map_err(sql)?;
                Ok(Some((stream, cursor, pending, batch)))
            })
            .await?;
        let Some((stream, cursor, pending, batch)) = pinned else {
            return Ok(None);
        };
        let expected = AuditAcknowledgement {
            stream_id: stream,
            through_sequence: pending.through_sequence,
            batch_sha256: pending.batch_sha256.clone(),
        };
        let ack: AuditAcknowledgement = sink.post(&batch).await?;
        if ack != expected {
            return Err(Error::Storage(
                "Audit sink acknowledgement does not match batch".into(),
            ));
        }
        let new = Cursor {
            through: pending.through_sequence,
            digest: pending.batch_sha256.clone(),
        };
        self.database()
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let current: Cursor = meta::get_json(&tx, &key)?.unwrap_or_default();
                let current_pending: Option<PendingBatch> = meta::get_json(&tx, &pending_key)?;
                if current != cursor || current_pending.as_ref() != Some(&pending) {
                    return Err(Error::Storage(
                        "Audit cursor or pending batch changed concurrently; reload before retrying"
                            .into(),
                    ));
                }
                meta::put_json(&tx, &key, &new)?;
                meta::delete(&tx, &pending_key)?;
                tx.commit().map_err(sql)
            })
            .await?;
        Ok(Some(ack))
    }
}
/// Canonical digest for this protocol: SHA-256 over the domain separation tag
/// `rustyschwab.audit_batch.v1\0` followed by the canonical JSON representation
/// of `batch` with an empty `batch_sha256` field.
pub fn audit_digest(batch: &AuditBatch) -> Result<String> {
    let mut body = batch.clone();
    body.batch_sha256.clear();
    let mut hasher = Sha256::new();
    hasher.update(AUDIT_BATCH_DOMAIN);
    hasher.update(serde_json::to_vec(&crate::utils::canonical_json(
        &serde_json::to_value(&body)?,
    ))?);
    let hash = hasher.finalize();
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}
