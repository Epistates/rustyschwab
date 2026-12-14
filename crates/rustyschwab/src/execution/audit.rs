use super::*;

impl OrderJournal {
    pub async fn approve(
        &self,
        principal: &str,
        digest: &str,
        operator: &str,
        expires_at: i64,
    ) -> Result<()> {
        if principal == operator
            || operator.trim().is_empty()
            || digest.len() != 64
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::InvalidParameter(
                "Approval requires a distinct operator and a SHA-256 intent digest".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        if expires_at <= now || expires_at > now + 3600 {
            return Err(Error::InvalidParameter(
                "Approval must expire within one hour".into(),
            ));
        }
        let principal = principal.to_owned();
        let digest = digest.to_owned();
        let operator = operator.to_owned();
        self.database
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let now = chrono::Utc::now().timestamp();
                if tx
                    .execute(
                        INSERT_APPROVAL,
                        rusqlite::params![digest, principal, expires_at, operator, now],
                    )
                    .map_err(sql)?
                    != 1
                {
                    return Err(Error::Duplicate(
                        "This intent is already approved, was spent on an order, or was \
                         revoked; only a lapsed approval can be granted again"
                            .into(),
                    ));
                }
                audit(
                    &tx,
                    "approval_granted",
                    &digest,
                    &serde_json::json!({
                        "principal": principal,
                        "operator": operator,
                        "expires_at": expires_at
                    }),
                )?;
                tx.commit().map_err(sql)?;
                Ok(())
            })
            .await
    }
    /// Note that `principal` asked for intent `digest` (`tool` with
    /// `arguments`) and it needs an operator's approval, so the operator
    /// can review what it is: see [`intents`](Self::intents). Returns how
    /// many times it has now been asked for, so a caller can tell the first.
    pub async fn record_intent(
        &self,
        principal: &str,
        digest: &str,
        tool: &str,
        arguments: &serde_json::Value,
    ) -> Result<i64> {
        let values = (
            digest.to_owned(),
            principal.to_owned(),
            tool.to_owned(),
            serde_json::to_string(arguments)?,
        );
        self.database
            .write(move |c| {
                c.query_row(
                    UPSERT_INTENT,
                    rusqlite::params![
                        values.0,
                        values.1,
                        values.2,
                        values.3,
                        chrono::Utc::now().timestamp_millis()
                    ],
                    |r| r.get(0),
                )
                .map_err(sql)
            })
            .await
    }
    /// Intents asked for since `since` (ms since the epoch), newest first,
    /// at most `limit`, each with where it stands; only `digest` if given.
    pub async fn intents(
        &self,
        digest: Option<&str>,
        since: i64,
        limit: u32,
    ) -> Result<Vec<IntentRecord>> {
        let digest = digest.map(str::to_owned);
        self.database
            .run(move |c| {
                let now = chrono::Utc::now().timestamp();
                let mut stmt = c.prepare(SELECT_INTENTS).map_err(sql)?;
                let rows = stmt
                    .query_map(rusqlite::params![digest, since, limit], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, Option<String>>(7)?,
                            r.get::<_, Option<i64>>(8)?,
                            r.get::<_, Option<bool>>(9)?,
                            r.get::<_, bool>(10)?,
                        ))
                    })
                    .map_err(sql)?;
                rows.map(|row| {
                    let (
                        digest,
                        principal,
                        tool,
                        arguments,
                        first_seen,
                        last_seen,
                        seen,
                        operator,
                        expires_at,
                        consumed,
                        revoked,
                    ) = row.map_err(sql)?;
                    let state = match (operator, expires_at, consumed) {
                        _ if revoked => IntentState::Revoked,
                        (Some(_), Some(_), Some(true)) => IntentState::Spent,
                        (Some(operator), Some(expires_at), _) if expires_at > now => {
                            IntentState::Approved {
                                operator,
                                expires_at,
                            }
                        }
                        (Some(_), Some(_), _) => IntentState::Lapsed,
                        _ => IntentState::Awaiting,
                    };
                    Ok(IntentRecord {
                        digest,
                        principal,
                        tool,
                        arguments: serde_json::from_str(&arguments)?,
                        first_seen,
                        last_seen,
                        seen,
                        state,
                    })
                })
                .collect()
            })
            .await
    }
    pub async fn approval_operator(&self, digest: &str) -> Result<Option<String>> {
        let digest = digest.to_owned();
        self.database
            .run(move |c| {
                use rusqlite::OptionalExtension;
                c.query_row(
                    "SELECT operator FROM approvals WHERE digest=?1",
                    [digest],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql)
            })
            .await
    }
    pub async fn is_approved(&self, principal: &str, digest: &str) -> Result<bool> {
        let principal = principal.to_owned();
        let digest = digest.to_owned();
        self.database
            .run(move |c| {
                c.query_row(
                    SELECT_APPROVAL_LIVE,
                    rusqlite::params![digest, principal, chrono::Utc::now().timestamp()],
                    |r| r.get(0),
                )
                .map_err(sql)
            })
            .await
    }
    /// Give back the one-use approval that submission `id` consumed, when the
    /// broker never saw it, so the same intent can be submitted again while
    /// the approval lasts. The caller vouches that nothing was sent (the SDK
    /// reports anything else as `SubmissionUnknown`), and `id`'s dedup key
    /// must be an approval digest, not an idempotency key. The submission
    /// must be resolved; its order tag is released with the approval, and a
    /// revoked approval stays revoked. Audited as `approval_refunded`.
    pub async fn refund_approval(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.database
            .write(move |c| {
                use rusqlite::OptionalExtension;
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let row: Option<(Option<String>, bool)> = tx
                    .query_row(SELECT_SUBMISSION_DEDUP, [&id], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()
                    .map_err(sql)?;
                let (digest, resolved) =
                    row.ok_or_else(|| Error::InvalidParameter("Submission is unknown".into()))?;
                let digest = digest.ok_or_else(|| {
                    Error::InvalidParameter("Submission consumed no approval".into())
                })?;
                if !resolved {
                    return Err(Error::InvalidParameter(
                        "Submission is unresolved; reconcile it first".into(),
                    ));
                }
                let revoked: bool = tx
                    .query_row(SELECT_APPROVAL_REVOKED, [&digest], |r| r.get(0))
                    .map_err(sql)?;
                if !revoked {
                    tx.execute("DELETE FROM consumed_approvals WHERE key=?1", [&digest])
                        .map_err(sql)?;
                    tx.execute("UPDATE approvals SET consumed=0 WHERE digest=?1", [&digest])
                        .map_err(sql)?;
                }
                tx.execute(RELEASE_ORDER_TAG, [&id]).map_err(sql)?;
                // The digest is unique across submissions; the retry takes it.
                tx.execute("UPDATE submissions SET dedup_key=NULL WHERE id=?1", [&id])
                    .map_err(sql)?;
                audit(
                    &tx,
                    "approval_refunded",
                    &id,
                    &serde_json::json!({"digest": digest, "revoked": revoked}),
                )?;
                tx.commit().map_err(sql)
            })
            .await
    }
    /// Release the risk reserved for resolved submission `id`, on an
    /// operator's evidence (its broker order is gone from view, say).
    /// Refused while the submission is unresolved: its order may be live.
    /// Audited as `risk_released_by_operator`.
    pub async fn release_reservation(
        &self,
        id: &str,
        operator: &str,
        evidence: &str,
    ) -> Result<()> {
        if operator.trim().is_empty() || evidence.trim().is_empty() {
            return Err(Error::InvalidParameter(
                "Operator and evidence are required".into(),
            ));
        }
        let (id, operator, evidence) = (id.to_owned(), operator.to_owned(), evidence.to_owned());
        self.database
            .write(move |c| {
                use rusqlite::OptionalExtension;
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let resolved: Option<bool> = tx
                    .query_row(
                        "SELECT outcome IS NOT NULL FROM submissions WHERE id=?1",
                        [&id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sql)?;
                match resolved {
                    None => return Err(Error::InvalidParameter("Submission is unknown".into())),
                    Some(false) => {
                        return Err(Error::InvalidParameter(
                            "Submission is unresolved; its order may be live. Reconcile it first"
                                .into(),
                        ));
                    }
                    Some(true) => {}
                }
                if tx.execute(RELEASE_RESERVATION, [&id]).map_err(sql)? != 1 {
                    return Err(Error::InvalidParameter(
                        "Submission holds no reservation".into(),
                    ));
                }
                audit(
                    &tx,
                    "risk_released_by_operator",
                    &id,
                    &serde_json::json!({"operator": operator, "evidence": evidence}),
                )?;
                tx.commit().map_err(sql)
            })
            .await
    }
    pub async fn revoke_approval(&self, digest: &str, operator: &str) -> Result<()> {
        let digest = digest.to_owned();
        let operator = operator.to_owned();
        self.database
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                tx.execute("UPDATE approvals SET consumed=1 WHERE digest=?1", [&digest])
                    .map_err(sql)?;
                // Tombstone also revokes an approval originally supplied in policy.
                tx.execute(INSERT_CONSUMED_APPROVAL_IF_NEW, [&digest])
                    .map_err(sql)?;
                audit(
                    &tx,
                    "approval_revoked",
                    &digest,
                    &serde_json::json!({"operator":operator}),
                )?;
                tx.commit().map_err(sql)?;
                Ok(())
            })
            .await
    }
}
