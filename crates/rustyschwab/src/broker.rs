//! Common gateway execution boundary for live and isolated paper backends.
use crate::{
    Result, SchwabClient,
    coordination::{Coordinator, Lease},
    execution::ExecutionStore,
    paper::PaperBroker,
    readiness::Readiness,
    types::trading::{OrderRequest, OrderSubmitResponse},
};
use rust_decimal::Decimal;
use std::{path::PathBuf, sync::Arc};

/// The market an order's price is judged against: the venue's latest bid,
/// ask, mark and last trade for one symbol, each absent when the venue
/// has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Touch {
    pub bid: Option<Decimal>,
    pub ask: Option<Decimal>,
    pub mark: Option<Decimal>,
    pub last: Option<Decimal>,
    /// Quote timestamp in Unix milliseconds, when reported by the venue.
    pub quote_time_ms: Option<i64>,
}
impl Touch {
    /// What a price is judged against: the ask for a buy and the bid for a
    /// sell, or with no such side the mark, then the last trade. Only
    /// positive prices count.
    pub fn reference(&self, buys: bool) -> Option<Decimal> {
        let touch = if buys { self.ask } else { self.bid };
        [touch, self.mark, self.last]
            .into_iter()
            .flatten()
            .find(|price| *price > Decimal::ZERO)
    }
}

/// Trading commands share gateway policy/approval enforcement. Each implementation
/// owns execution and accounting; paper never constructs a live client.
#[async_trait::async_trait]
pub trait TradingBackend: Send + Sync {
    fn mode(&self) -> &'static str;
    fn execution_store(&self) -> Arc<dyn ExecutionStore>;
    fn coordinator(&self) -> Arc<dyn Coordinator>;
    fn principal_journal_path(&self, principal_digest: &str) -> PathBuf;
    fn begin_drain(&self);
    fn paper(&self) -> Option<&PaperBroker> {
        None
    }
    async fn readiness(&self, accounts: &[String], max_age_ms: i64) -> Result<Readiness>;
    async fn place_order_fenced(
        &self,
        account: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse>;
    async fn replace_order_fenced(
        &self,
        account: &str,
        id: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse>;
    async fn cancel_order(&self, account: &str, id: &str) -> Result<()>;
    /// The venue's market for `symbol`, for price checks; `None` when it has
    /// none. The default knows no market, so a check that needs one fails
    /// closed.
    async fn touch(&self, _symbol: &str) -> Result<Option<Touch>> {
        Ok(None)
    }
    /// IDs of the orders on `account` that are still working (not filled,
    /// cancelled, rejected, expired or replaced), parents and children.
    async fn working_orders(&self, account: &str) -> Result<Vec<String>>;
    /// The kill switch's second half: cancel every working order on
    /// `account`, one by one, and say how each went. Halting first (so
    /// nothing new is placed meanwhile) is the caller's part.
    async fn cancel_working_orders(&self, account: &str) -> Result<Vec<(String, Result<()>)>> {
        let mut outcomes = Vec::new();
        for id in self.working_orders(account).await? {
            let outcome = self.cancel_order(account, &id).await;
            outcomes.push((id, outcome));
        }
        Ok(outcomes)
    }
    async fn halt_submissions(&self, reason: &str, operator: &str) -> Result<()> {
        self.execution_store()
            .set_operator_halt(Some(reason.to_owned()), operator)
            .await
    }
    async fn clear_operator_halt(&self, operator: &str) -> Result<()> {
        self.execution_store()
            .set_operator_halt(None, operator)
            .await
    }
    async fn operator_halt(&self) -> Result<Option<String>> {
        self.execution_store().operator_halt().await
    }
    /// The account-level risk check a submission of `order` (replacing
    /// `replaces`, if any) would meet, without reserving anything: an
    /// advisory pre-flight. The default (and the paper venue, which judges
    /// its limits at submission) finds nothing to object to.
    async fn check_risk(
        &self,
        _account: &str,
        _order: &OrderRequest,
        _replaces: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }
    /// Local admission for a new submission, for a gateway to check before
    /// it consumes a one-use approval. Advisory: each submission checks
    /// again inside its own transaction.
    async fn submission_admission(&self) -> Result<()> {
        if self.operator_halt().await?.is_some() {
            return Err(crate::Error::Halted(
                "Operator trading halt is active".into(),
            ));
        }
        Ok(())
    }
}
#[async_trait::async_trait]
impl TradingBackend for SchwabClient {
    fn mode(&self) -> &'static str {
        "live"
    }
    fn execution_store(&self) -> Arc<dyn ExecutionStore> {
        self.execution_store()
    }
    fn coordinator(&self) -> Arc<dyn Coordinator> {
        self.coordinator()
    }
    fn principal_journal_path(&self, digest: &str) -> PathBuf {
        self.auth_manager()
            .config()
            .tokens_file
            .with_extension("orders.json")
            .with_extension(format!("{digest}.audit.json"))
    }
    fn begin_drain(&self) {
        self.begin_drain();
    }
    async fn readiness(&self, accounts: &[String], max_age_ms: i64) -> Result<Readiness> {
        self.readiness(accounts, max_age_ms).await
    }
    async fn place_order_fenced(
        &self,
        account: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse> {
        self.place_order_fenced(account, order, lease).await
    }
    async fn replace_order_fenced(
        &self,
        account: &str,
        id: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse> {
        self.replace_order_fenced(account, id, order, lease).await
    }
    async fn cancel_order(&self, account: &str, id: &str) -> Result<()> {
        self.cancel_order(account, id).await
    }
    async fn touch(&self, symbol: &str) -> Result<Option<Touch>> {
        use crate::types::market_data::QuoteField;
        let item = self
            .get_quote_with_options(symbol, &[QuoteField::Quote])
            .await?;
        let price = |value: Option<f64>| {
            value
                .filter(|v| v.is_finite())
                .and_then(|v| v.to_string().parse::<Decimal>().ok())
        };
        Ok(item.quote.map(|quote| Touch {
            bid: price(quote.bid_price),
            ask: price(quote.ask_price),
            mark: price(quote.mark),
            last: price(quote.last_price),
            quote_time_ms: quote.quote_time,
        }))
    }
    async fn working_orders(&self, account: &str) -> Result<Vec<String>> {
        use crate::{client::Op, types::trading::OrderStatus};
        use serde_json::Value;
        use std::collections::BTreeSet;

        fn collect_value(order: &Value, ids: &mut BTreeSet<String>) {
            let terminal = order
                .get("status")
                .and_then(|s| serde_json::from_value::<OrderStatus>(s.clone()).ok())
                .is_some_and(|s| s.is_terminal());
            let cancelable = order.get("cancelable").and_then(Value::as_bool) != Some(false);
            if !terminal
                && cancelable
                && let Some(id) = crate::reconciliation::broker_id(order.get("orderId"))
            {
                ids.insert(id);
                // Canceling a cancelable parent already covers its children.
                return;
            }
            if let Some(children) = order.get("childOrderStrategies").and_then(Value::as_array) {
                for child in children {
                    collect_value(child, ids);
                }
            }
        }

        let now = self.clock().now();
        let from = now - jiff::SignedDuration::from_hours(59 * 24);
        let to = now + jiff::SignedDuration::from_secs(60);
        let mut orders = self
            .fetch_order_windows(
                account,
                from,
                to,
                128,
                Op::protective_read("working_orders"),
            )
            .await?;
        for stored in self
            .execution_store()
            .reconciliation_targets(account)
            .await?
        {
            let Some(id) = crate::execution::canonical_order_id(&stored) else {
                continue;
            };
            if orders.contains_key(&id) {
                continue;
            }
            match self
                .request::<Value>(
                    Op::protective_read("working_order"),
                    reqwest::Method::GET,
                    &crate::client::order_path(account, &id)?,
                )
                .await
            {
                Ok(order) => {
                    orders.insert(id, order);
                }
                Err(error) if error.http_status() == Some(reqwest::StatusCode::NOT_FOUND) => {}
                Err(error) => return Err(error),
            }
        }
        let mut ids = BTreeSet::new();
        for order in orders.values() {
            collect_value(order, &mut ids);
        }
        Ok(ids.into_iter().collect())
    }
    async fn submission_admission(&self) -> Result<()> {
        self.submission_admission().await
    }
    async fn check_risk(
        &self,
        account: &str,
        order: &OrderRequest,
        replaces: Option<&str>,
    ) -> Result<()> {
        // Screened first, as a submission is, so the check finds the same
        // reason the submission would.
        match self.risk_provider() {
            Some(risk) => {
                risk.screen(account, order, self).await?;
                risk.check(account, order, replaces).await
            }
            None => Ok(()),
        }
    }
}
#[async_trait::async_trait]
impl TradingBackend for PaperBroker {
    fn mode(&self) -> &'static str {
        "paper"
    }
    fn execution_store(&self) -> Arc<dyn ExecutionStore> {
        Arc::new(self.order_journal().clone())
    }
    fn coordinator(&self) -> Arc<dyn Coordinator> {
        Arc::new(self.order_journal().database().clone())
    }
    fn principal_journal_path(&self, digest: &str) -> PathBuf {
        self.order_journal()
            .path()
            .with_extension(format!("{digest}.paper-audit.sqlite3"))
    }
    fn begin_drain(&self) {
        self.begin_drain();
    }
    fn paper(&self) -> Option<&PaperBroker> {
        Some(self)
    }
    async fn operator_halt(&self) -> Result<Option<String>> {
        self.operator_halt_read().await
    }
    async fn readiness(&self, accounts: &[String], _max_age_ms: i64) -> Result<Readiness> {
        let storage_healthy = if self.is_read_only() {
            self.read_only_healthcheck().await.is_ok()
        } else {
            self.execution_store().healthcheck().await.is_ok()
        };
        let mut missing = 0;
        for account in accounts {
            if !self.config().accounts.contains_key(account) {
                missing += 1;
            }
        }
        let (pending_submissions, report, halted) = if storage_healthy {
            (
                self.pending_count_for_read(accounts).await?,
                self.status().await?,
                self.operator_halt_read().await?,
            )
        } else {
            (0, false, None)
        };
        let trading_ready = storage_healthy
            && pending_submissions == 0
            && report
            && missing == 0
            && !accounts.is_empty()
            && !self.is_draining()
            && halted.is_none();
        metrics::gauge!(crate::metrics::PENDING_SUBMISSIONS).set(pending_submissions as f64);
        metrics::gauge!(crate::metrics::UNRECONCILED_ACCOUNTS).set(missing as f64);
        metrics::gauge!(crate::metrics::TRADING_READY).set(if trading_ready { 1.0 } else { 0.0 });
        Ok(Readiness {
            reads_ready: storage_healthy,
            trading_ready,
            tokens_valid: false,
            storage_healthy,
            pending_submissions,
            unreconciled_accounts: missing,
            oldest_baseline_age_ms: None,
            circuit_open: false,
        })
    }
    async fn place_order_fenced(
        &self,
        account: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse> {
        self.place_order_fenced(account, order, lease).await
    }
    async fn replace_order_fenced(
        &self,
        account: &str,
        id: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<OrderSubmitResponse> {
        self.replace_order_fenced(account, id, order, lease).await
    }
    async fn cancel_order(&self, account: &str, id: &str) -> Result<()> {
        self.cancel_order(account, id).await
    }
    async fn touch(&self, symbol: &str) -> Result<Option<Touch>> {
        Ok(self
            .quote(symbol)
            .await?
            .filter(|quote| quote.fresh)
            .map(|quote| Touch {
                bid: Some(quote.bid),
                ask: Some(quote.ask),
                quote_time_ms: Some(quote.source_at_ms),
                ..Touch::default()
            }))
    }
    async fn working_orders(&self, account: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut after = 0;
        loop {
            let page = self.orders(account, after, 1000).await?;
            let Some(last) = page.last() else {
                return Ok(ids);
            };
            after = last
                .order_id
                .parse()
                .map_err(|_| crate::Error::Storage("Invalid paper order ID".into()))?;
            ids.extend(
                page.iter()
                    .filter(|order| order.status.is_open())
                    .map(|order| order.order_id.clone()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_is_the_far_touch_then_the_mark_then_the_last() {
        let price = |v: i64| Some(Decimal::new(v, 1));
        let full = Touch {
            bid: price(995),
            ask: price(1005),
            mark: price(1000),
            last: price(1001),
            quote_time_ms: None,
        };
        assert_eq!(full.reference(true), price(1005));
        assert_eq!(full.reference(false), price(995));
        let one_sided = Touch {
            bid: Some(Decimal::ZERO),
            ..full
        };
        assert_eq!(one_sided.reference(false), price(1000));
        let last = Touch {
            last: price(420),
            ..Touch::default()
        };
        assert_eq!(last.reference(true), price(420));
        assert_eq!(Touch::default().reference(true), None);
        assert_eq!(Touch::default().quote_time_ms, None);
    }
}
