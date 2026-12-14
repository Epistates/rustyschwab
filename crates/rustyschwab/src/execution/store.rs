use super::*;

/// Atomic storage boundary for deployments using a remote transactional ledger.
/// Implementations must enforce one pending intent per account and permanent
/// deduplication tombstones in the same transaction as intent insertion.
#[async_trait::async_trait]
pub trait ExecutionStore: Send + Sync {
    async fn begin_once(
        &self,
        account: &str,
        operation: &str,
        request: serde_json::Value,
        dedup_key: Option<String>,
    ) -> Result<String>;
    async fn finish(&self, id: &str, outcome: SubmissionOutcome) -> Result<()>;
    /// Mark an unresolved intent as possibly transmitted, immediately before
    /// it leaves; fail, without arming, if it is already resolved. See
    /// [`OrderJournal::arm`].
    async fn arm(&self, id: &str) -> Result<()>;
    async fn records(&self) -> Result<Vec<SubmissionRecord>>;
    /// The account's intents reconciliation must still place: unresolved,
    /// or accepted without a broker order ID. The default filters
    /// [`records`](Self::records); stores that can query should.
    async fn unresolved_records(&self, account: &str) -> Result<Vec<SubmissionRecord>> {
        Ok(self
            .records()
            .await?
            .into_iter()
            .filter(|r| {
                r.account == account
                    && matches!(
                        r.outcome,
                        None | Some(SubmissionOutcome::Accepted { order_id: None })
                    )
            })
            .collect())
    }
    /// The latest submission on `account` whose request carried order tag
    /// `tag`. The default scans [`records`](Self::records).
    async fn submission_by_tag(
        &self,
        account: &str,
        tag: &str,
    ) -> Result<Option<SubmissionRecord>> {
        Ok(self
            .records()
            .await?
            .into_iter()
            .filter(|r| {
                r.account == account
                    && r.request.get("tag").and_then(serde_json::Value::as_str) == Some(tag)
            })
            .max_by_key(|r| r.created_at))
    }
    /// Drop `order_id` if this store holds it only as a reference it never
    /// saw the broker answer for (the broker then said it has no such
    /// order). Returns whether one was dropped; an observed order is kept.
    async fn forget_placeholder(&self, account: &str, order_id: &str) -> Result<bool>;
    /// Whether order tag `tag` is spent on `account`: an accepted or
    /// unresolved submission carries it, or the broker holds an order
    /// under it. A tag that is not spent reached no venue through this
    /// store.
    async fn tag_spent(&self, account: &str, tag: &str) -> Result<bool>;
    async fn invalidate_account(&self, account: &str, generation: u64) -> Result<()>;
    async fn account_state(
        &self,
        account: &str,
    ) -> Result<Option<crate::reconciliation::AccountState>>;
    async fn reconcile_snapshot(
        &self,
        account: &str,
        generation: u64,
        started_at: i64,
        snapshot: serde_json::Value,
        orders: Vec<serde_json::Value>,
    ) -> Result<crate::reconciliation::ReconciliationReport>;
    async fn audit_page(&self, after: i64, limit: u32) -> Result<Vec<AuditEvent>>;
    /// Verify the audit hash chain of the store behind this handle.
    async fn verify_audit(&self) -> Result<crate::audit_chain::AuditChainReport>;
    async fn healthcheck(&self) -> Result<()>;
    async fn pending_count(&self) -> Result<usize>;
    /// Unresolved submissions on these accounts: what blocks their next
    /// submission. The default counts every account, which can only
    /// over-report; stores that can filter should.
    async fn pending_count_for(&self, accounts: &[String]) -> Result<usize> {
        let _ = accounts;
        self.pending_count().await
    }
    async fn reconciliation_targets(&self, account: &str) -> Result<Vec<String>>;
    /// Keep a reference to broker order `order_id` for reconciliation to
    /// read; refused unless it is a broker order ID ([`is_broker_order_id`]).
    async fn track_order(&self, account: &str, order_id: &str) -> Result<()>;
    /// Store the broker's current view of one order (its payload as
    /// `GET .../orders/{id}` returns it), as a reconciliation pass would.
    /// Refused unless its `orderId`, a JSON string or number, is a broker
    /// order ID ([`is_broker_order_id`]).
    async fn record_order(&self, account: &str, order: serde_json::Value) -> Result<()>;
    async fn operator_halt(&self) -> Result<Option<String>>;
    async fn set_operator_halt(&self, reason: Option<String>, operator: &str) -> Result<()>;
}
#[async_trait::async_trait]
impl ExecutionStore for OrderJournal {
    async fn reconciliation_targets(&self, account: &str) -> Result<Vec<String>> {
        let account = account.to_owned();
        self.database
            .run(move |c| {
                let mut stmt = c.prepare(SELECT_RECONCILIATION_TARGETS).map_err(sql)?;
                stmt.query_map([account], |r| r.get(0))
                    .map_err(sql)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql)
            })
            .await
    }
    async fn track_order(&self, account: &str, order_id: &str) -> Result<()> {
        if !is_broker_order_id(order_id) {
            return Err(Error::InvalidParameter(
                "Numeric broker order ID required".into(),
            ));
        }
        let account = account.to_owned();
        let id = order_id.to_owned();
        self.database
            .write(move |c| {
                c.execute(
                    "INSERT OR IGNORE INTO orders VALUES(?1,?2,0,?3)",
                    rusqlite::params![
                        account,
                        id,
                        serde_json::json!({"orderId":id,"status":"UNKNOWN"}).to_string()
                    ],
                )
                .map_err(sql)?;
                Ok(())
            })
            .await
    }
    async fn record_order(&self, account: &str, order: serde_json::Value) -> Result<()> {
        if crate::reconciliation::broker_id(order.get("orderId")).is_none() {
            return Err(Error::InvalidParameter(
                "Broker order payload has no order ID".into(),
            ));
        }
        let account = account.to_owned();
        let clock = self.database.clock().clone();
        self.database
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let mut activities = 0;
                crate::reconciliation::persist_order(
                    &tx,
                    &account,
                    &order,
                    clock.now().timestamp_millis(),
                    &mut activities,
                )?;
                tx.commit().map_err(sql)
            })
            .await
    }
    async fn operator_halt(&self) -> Result<Option<String>> {
        self.database.run(|c| meta::get(c, OPERATOR_HALT_KEY)).await
    }
    async fn set_operator_halt(&self, reason: Option<String>, operator: &str) -> Result<()> {
        if operator.trim().is_empty() || reason.as_ref().is_some_and(|r| r.trim().is_empty()) {
            return Err(Error::InvalidParameter(
                "Operator and halt reason must be nonempty".into(),
            ));
        }
        let operator = operator.to_owned();
        self.database
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                record_operator_halt(&tx, reason.as_deref(), &operator)?;
                tx.commit().map_err(sql)
            })
            .await
    }
    async fn begin_once(
        &self,
        account: &str,
        operation: &str,
        request: serde_json::Value,
        dedup_key: Option<String>,
    ) -> Result<String> {
        OrderJournal::begin_once(self, account, operation, request, dedup_key).await
    }
    async fn finish(&self, id: &str, outcome: SubmissionOutcome) -> Result<()> {
        OrderJournal::finish(self, id, outcome).await
    }
    async fn arm(&self, id: &str) -> Result<()> {
        OrderJournal::arm(self, id).await
    }
    async fn records(&self) -> Result<Vec<SubmissionRecord>> {
        OrderJournal::records(self).await
    }
    async fn unresolved_records(&self, account: &str) -> Result<Vec<SubmissionRecord>> {
        let account = account.to_owned();
        self.database
            .run(move |c| query_submissions(c, SELECT_UNRESOLVED_SUBMISSIONS, [account]))
            .await
    }
    async fn submission_by_tag(
        &self,
        account: &str,
        tag: &str,
    ) -> Result<Option<SubmissionRecord>> {
        let account = account.to_owned();
        let tag = tag.to_owned();
        self.database
            .run(move |c| Ok(query_submissions(c, SELECT_SUBMISSION_BY_TAG, [account, tag])?.pop()))
            .await
    }
    async fn tag_spent(&self, account: &str, tag: &str) -> Result<bool> {
        let account = account.to_owned();
        let tag = tag.to_owned();
        self.database
            .run(move |c| {
                c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM used_order_tags WHERE account=?1 AND tag=?2)",
                    [account, tag],
                    |r| r.get(0),
                )
                .map_err(sql)
            })
            .await
    }
    async fn forget_placeholder(&self, account: &str, order_id: &str) -> Result<bool> {
        let account = account.to_owned();
        let order_id = order_id.to_owned();
        self.database
            .write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let dropped = tx
                    .execute(DELETE_ORDER_PLACEHOLDER, [&account, &order_id])
                    .map_err(sql)?
                    == 1;
                if dropped {
                    audit(
                        &tx,
                        "order_placeholder_dropped",
                        &order_id,
                        &serde_json::json!({"account": account}),
                    )?;
                }
                tx.commit().map_err(sql)?;
                Ok(dropped)
            })
            .await
    }
    async fn invalidate_account(&self, account: &str, generation: u64) -> Result<()> {
        self.database.invalidate_account(account, generation).await
    }
    async fn account_state(
        &self,
        account: &str,
    ) -> Result<Option<crate::reconciliation::AccountState>> {
        self.database.account_state(account).await
    }
    async fn reconcile_snapshot(
        &self,
        account: &str,
        generation: u64,
        started_at: i64,
        snapshot: serde_json::Value,
        orders: Vec<serde_json::Value>,
    ) -> Result<crate::reconciliation::ReconciliationReport> {
        self.database
            .reconcile_snapshot(account, generation, started_at, snapshot, orders)
            .await
    }
    async fn audit_page(&self, after: i64, limit: u32) -> Result<Vec<AuditEvent>> {
        OrderJournal::audit_page(self, after, limit).await
    }
    async fn verify_audit(&self) -> Result<crate::audit_chain::AuditChainReport> {
        OrderJournal::verify_audit(self).await
    }
    async fn pending_count(&self) -> Result<usize> {
        self.database
            .run(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM submissions WHERE outcome IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n as usize)
                .map_err(sql)
            })
            .await
    }
    async fn pending_count_for(&self, accounts: &[String]) -> Result<usize> {
        let accounts = serde_json::to_string(accounts)?;
        self.database
            .run(move |c| {
                c.query_row(
                    "SELECT COUNT(*) FROM submissions WHERE outcome IS NULL \
                     AND account IN (SELECT value FROM json_each(?1))",
                    [accounts],
                    |r| r.get::<_, i64>(0),
                )
                .map(|n| n as usize)
                .map_err(sql)
            })
            .await
    }
    async fn healthcheck(&self) -> Result<()> {
        self.database
            .write(|c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                tx.commit().map_err(sql)
            })
            .await
    }
}
