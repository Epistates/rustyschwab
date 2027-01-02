use super::*;

impl AuthorizedServer {
    pub(super) fn audience(&self) -> guidance::Audience<'_> {
        guidance::Audience::new(
            Some(&self.principal.tools),
            self.inner.switches(),
            self.inner.backend().mode(),
        )
    }
    /// Authorize one call and answer it, or, for a write, leave it staged
    /// for its audit record ([`write`](Self::write)). A `ToolFailure` here is
    /// a denial the model must see; the inner result is whatever the tool
    /// itself produced.
    ///
    /// The intent digest, and therefore approval, binds the arguments as the
    /// model sent them; the tag defaulted from it is added only to the
    /// dispatched copy, which is what the audit record keeps.
    pub(super) async fn dispatch(
        &self,
        name: &str,
        args: Value,
        ctx: &CallToolContext,
    ) -> Result<Staged, Refusal> {
        match name {
            "check_order" => return Ok(Staged::Answered(self.check_order(args).await?)),
            "get_server_status" => {
                return Ok(Staged::Answered(self.get_server_status(args).await?));
            }
            "get_trade_journal" => {
                return Ok(Staged::Answered(self.get_trade_journal(args).await?));
            }
            "get_performance" => return Ok(Staged::Answered(self.get_performance(args).await?)),
            _ => {}
        }
        let submission = matches!(name, "place_order" | "replace_order");
        if submission {
            // An earlier dispatch interrupted by a process exit would block
            // this one (and may hold its approval): settle it first, from
            // the venue's journal, where that decides it.
            self.settle_stranded().await;
        }
        let digest = intent_digest(name, &args);
        let wait = approval_wait(&args)?;
        let effective = self.effective_policy(name, &digest).await?;
        // Under the mode in force: an order that needs no approval (below a
        // threshold, or delegated) consumes none.
        let mut approval_applies = effective.approval_applies(name, &args);
        let authorized = effective.authorize(name, &args);
        // The price collar reads the market, so it is judged once the
        // policy passes (an approval aside): an operator is never asked to
        // approve an order the collar refuses.
        if submission
            && authorized
                .as_ref()
                .err()
                .is_none_or(|f| f.code == FailureCode::ApprovalRequired)
        {
            self.check_collar(&args).await?;
        }
        let waited = match authorized {
            Ok(()) => None,
            Err(failure) => {
                let approvable = failure.code == FailureCode::ApprovalRequired;
                if approvable {
                    self.note_intent(name, &digest, &args).await;
                }
                if !(submission && approvable) {
                    return Err(failure.into());
                }
                let started = tokio::time::Instant::now();
                let effective = if self.principal.client_approval
                    && self.ask_client(name, &digest, &args, ctx).await?
                {
                    self.effective_policy(name, &digest).await?
                } else {
                    let Some(wait) = wait else {
                        return Err(failure.into());
                    };
                    self.await_approval(name, &args, &digest, wait, ctx).await?
                };
                effective.authorize(name, &args)?;
                approval_applies = effective.approval_applies(name, &args);
                // The market may have moved while the approver decided.
                self.check_collar(&args).await?;
                Some(waited_ms(started))
            }
        };
        if submission {
            // Re-check delegation and authorization right before `begin_once()`
            // so a grant revoked or lapsed while `check_collar` ran takes effect.
            let mut rechecked = (*self.principal).clone();
            crate::delegation::apply(&mut rechecked, &self.audit)
                .await
                .map_err(|e| ToolFailure::internal("Delegation store unavailable", e))?;
            if rechecked.require_approval
                && self
                    .audit
                    .is_approved(&rechecked.name, &digest)
                    .await
                    .map_err(|e| ToolFailure::internal("Approval store unavailable", e))?
            {
                rechecked.approved_intents.insert(digest.clone());
            }
            rechecked.authorize(name, &args)?;
            approval_applies = rechecked.approval_applies(name, &args);
        }
        let write = submission || name == "cancel_order";
        // The last point a call can be called off. A cancellation is a
        // token the handler is told about, not something that stops it, so
        // it is read here: before the audit record nothing has been sent,
        // and after it the write is the journal's to finish.
        if write && ctx.base.cancellation.is_cancelled() {
            if let Some(waited) = waited {
                self.note_hold_ended(name, &digest, HoldEnd::Cancelled, waited)
                    .await;
            }
            return Err(called_off(&digest).into());
        }
        let args = if submission {
            tag_intent(args, &digest)
        } else {
            args
        };
        if !write {
            let stream_control = matches!(
                name,
                "stream_connect"
                    | "stream_disconnect"
                    | "stream_subscribe"
                    | "stream_unsubscribe"
                    | "stream_set_service_fields"
            );
            let audited = stream_control.then(|| args.clone());
            let result = self.call_inner(name, args, ctx).await;
            // The stream is shared by the whole server: who changed it, and
            // how, belongs in the audit trail.
            if let Some(arguments) = audited {
                let outcome = crate::journal::Dispatch::of(&result).evidence();
                if let Err(e) = self
                    .audit
                    .record_event(
                        "stream_control",
                        &self.principal.name,
                        serde_json::json!({"tool": name, "arguments": arguments, "outcome": outcome}),
                    )
                    .await
                {
                    tracing::warn!(error = %e, tool = name, "stream control was not audited");
                }
            }
            return Ok(Staged::Answered(result));
        }
        let dedup = if approval_applies {
            // The audit consumes this one-use approval, so refuse here
            // what the tool would refuse before sending; a refusal
            // after it would leave the operator to approve a new intent.
            self.inner.switches().require(name)?;
            self.inner.backend().submission_admission().await?;
            Some(digest.clone())
        } else {
            None
        };
        // Cancellation must remain available while a submission audit is pending.
        let scope = if name == "cancel_order" {
            format!("{}:cancel:{}", self.principal.name, uuid::Uuid::new_v4())
        } else {
            self.principal.name.clone()
        };
        let mut request = serde_json::json!({
            "principal": self.principal.name,
            "intentDigest": digest,
            // Not the transport's JSON-RPC id, which the dispatcher
            // keeps: a fresh id for correlating this record in logs.
            "requestId": uuid::Uuid::new_v4().to_string(),
            "arguments": args,
        });
        if let Some(ms) = waited {
            request["approvalWaitedMs"] = ms.into();
        }
        Ok(Staged::Write(Write {
            name: name.to_owned(),
            args,
            digest,
            scope,
            request,
            dedup,
        }))
    }

    /// Run tool `name` on the inner server, its argument-extraction failures
    /// brought into the contract.
    async fn call_inner(
        &self,
        name: &str,
        args: Value,
        ctx: &CallToolContext,
    ) -> McpResult<ToolResult> {
        let arguments = match args {
            Value::Object(arguments) => arguments,
            _ => serde_json::Map::new(),
        };
        self.inner
            .call_tool(ctx, neutral::CallToolParams::new(name, arguments))
            .await
            .map(crate::contract::normalize)
    }

    /// The audited half of [`dispatch`](Self::dispatch): run the tool and
    /// record how it ended against `id`.
    pub(super) async fn audited(
        &self,
        name: &str,
        args: Value,
        ctx: &CallToolContext,
        (id, consumed_approval): (String, bool),
    ) -> Result<McpResult<ToolResult>, ToolFailure> {
        #[cfg(test)]
        tokio::time::sleep(self.stalls.write).await;
        // Verify the audit row is still unresolved before dispatching to the
        // venue so a row settled externally cannot cause a duplicate write.
        match self.audit.record(&id).await {
            Ok(Some(record)) if record.outcome.is_none() => {}
            Ok(Some(_)) => {
                return Err(ToolFailure::new(
                    FailureCode::ReconciliationRequired,
                    "Submission audit record was already resolved before dispatch; \
                     reconcile before retrying",
                )
                .with_attempt(id));
            }
            Ok(None) => {
                return Err(ToolFailure::new(
                    FailureCode::ReconciliationRequired,
                    "Submission audit record is missing before dispatch; \
                     reconcile before retrying",
                )
                .with_attempt(id));
            }
            Err(e) => {
                return Err(ToolFailure::internal("Audit record check failed", e));
            }
        }
        // Judged with the audit record open: this principal has no other
        // submission in flight, so none can take the same budget.
        let budget =
            crate::guardrails::check_budget(&self.principal, &self.audit, name, &args, &id).await;
        let result = match budget.map_err(ToolFailure::from) {
            Ok(()) => self.call_inner(name, args, ctx).await,
            Err(failure) => Ok(failure.into_result()),
        };
        // The SDK journal owns broker reconciliation. Keep dispatch outcome
        // attribution separately without claiming a tool success is a fill.
        let dispatch = crate::journal::Dispatch::of(&result);
        let outcome = rustyschwab::execution::SubmissionOutcome::Reconciled {
            evidence: dispatch.evidence(),
        };
        self.audit.finish(&id, outcome).await.map_err(|e| {
            ToolFailure::new(
                FailureCode::ReconciliationRequired,
                format!(
                    "Execution may have completed but the audit commit failed ({e}); \
                     reconcile before retrying"
                ),
            )
            .with_attempt(id.clone())
        })?;
        // Refused before anything reached the broker: the approval is
        // not spent, so the same intent may go once the refusal clears.
        if consumed_approval
            && let crate::journal::Dispatch::Failed { code: Some(code) } = dispatch
            && code.keeps_approval()
            && let Err(e) = self.audit.refund_approval(&id).await
        {
            tracing::warn!(attempt = %id, error = %e, "approval refund failed; it stays spent");
        }
        Ok(result)
    }

    /// The principal's price collar on the order in `args`; see
    /// [`crate::guardrails`].
    async fn check_collar(&self, args: &Value) -> Result<(), ToolFailure> {
        crate::guardrails::check_collar(
            &self.principal,
            self.inner.backend().trading(),
            args,
            self.inner.backend().clock().now().as_millisecond(),
        )
        .await
        .map_err(ToolFailure::from)
    }

    /// Record an intent that needs the operator's approval, as it would be
    /// dispatched (with its default tag), so the operator can review the
    /// order rather than a bare digest (see [`crate::approvals`]).
    async fn note_intent(&self, name: &str, digest: &str, args: &Value) {
        let dispatched = tag_intent(args.clone(), digest);
        match self
            .audit
            .record_intent(&self.principal.name, digest, name, &dispatched)
            .await
        {
            Ok(1) => {
                if let Some(notifier) = &self.notifier {
                    notifier.notify(&self.principal.name, digest, name, &dispatched);
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not record an intent awaiting approval"),
        }
    }

    /// Settle this principal's stranded submission records; see
    /// [`crate::journal::settle_stranded`]. Failures are logged and leave
    /// the record for an operator.
    async fn settle_stranded(&self) {
        use rustyschwab::execution::ExecutionStore;
        let Ok(pending) = self.audit.unresolved_records(&self.principal.name).await else {
            return;
        };
        let venue = self.inner.backend().trading().execution_store();
        for record in pending {
            if self.active_attempts.contains(&record.attempt_id) {
                continue;
            }
            if let Err(e) =
                crate::journal::settle_stranded(&self.audit, venue.as_ref(), &record.attempt_id)
                    .await
            {
                tracing::warn!(attempt = %record.attempt_id, error = %e, "could not settle a stranded dispatch");
            }
        }
    }

    /// The principal as it stands for a submission: the operator's
    /// delegation in force applied to its approval mode, and a durable
    /// operator approval of the intent `digest` merged in, when approvals
    /// are required.
    async fn effective_policy(
        &self,
        name: &str,
        digest: &str,
    ) -> Result<PrincipalPolicy, ToolFailure> {
        let mut effective = (*self.principal).clone();
        if matches!(name, "place_order" | "replace_order") {
            crate::delegation::apply(&mut effective, &self.audit)
                .await
                .map_err(|e| ToolFailure::internal("Delegation store unavailable", e))?;
        }
        if effective.require_approval
            && matches!(name, "place_order" | "replace_order")
            && self
                .audit
                .is_approved(&effective.name, digest)
                .await
                .map_err(|e| ToolFailure::internal("Approval store unavailable", e))?
        {
            effective.approved_intents.insert(digest.to_owned());
        }
        Ok(effective)
    }

    /// `check_order` under this principal: the tool and account must be
    /// permitted, then the submission the arguments describe is evaluated
    /// as [`dispatch`](Self::dispatch) would judge it, durable approvals
    /// included. Nothing is audited.
    async fn check_order(&self, args: Value) -> Result<McpResult<ToolResult>, ToolFailure> {
        self.principal.authorize("check_order", &args)?;
        Ok(crate::contract::run("check_order", async {
            let (name, args) = crate::preflight::Request::parse(args)?.intent();
            let digest = intent_digest(name, &args);
            let effective = self.effective_policy(name, &digest).await?;
            let verdict = crate::preflight::evaluate(
                self.inner.backend(),
                Some((&effective, &self.audit)),
                self.inner.switches(),
                name,
                &args,
            )
            .await?;
            // Only for a principal that could use the approval: one holding
            // just `check_order` would otherwise fill the operator's queue,
            // and fire the webhook, with approvals that can never be spent.
            if self.principal.tools.contains(name)
                && verdict
                    .reasons
                    .iter()
                    .any(|r| r.code == FailureCode::ApprovalRequired)
            {
                self.note_intent(name, &digest, &args).await;
            }
            Ok(crate::contract::local(verdict.into_payload()?))
        })
        .await)
    }

    /// Ask the client's user to approve intent `digest` (an MCP form
    /// elicitation describing the order, as an operator would read it),
    /// for a principal whose operator delegated approval to the client.
    ///
    /// `Ok(true)`: approved, and recorded in the approval store as granted
    /// by [`CLIENT_APPROVER_PREFIX`] and the principal's name, for
    /// [`CLIENT_APPROVAL_SECS`]. `Ok(false)`: the client cannot be asked
    /// (no client channel, no elicitation capability), so the operator path
    /// applies. A decline, a dismissal, no answer within
    /// [`MAX_APPROVAL_WAIT_MS`], or the call being called off while the
    /// question is open refuses the order.
    ///
    /// On the stateless revision the question suspends the call
    /// ([`Refusal::Protocol`]) and the client calls again with the answer,
    /// running the dispatch from the top: everything before this is safe to
    /// repeat, and an approval this answer already recorded is honored.
    async fn ask_client(
        &self,
        name: &str,
        digest: &str,
        args: &Value,
        ctx: &CallToolContext,
    ) -> Result<bool, Refusal> {
        use std::fmt::Write;
        let dispatched = tag_intent(args.clone(), digest);
        let mut message = format!(
            "Approve this order?\n{}",
            crate::approvals::describe(name, &dispatched)
        );
        if let Some(rationale) = args.get("rationale").and_then(Value::as_str) {
            let safe = crate::approvals::shown(rationale);
            let _ = write!(message, "\nThe model's reason, in its words: {safe:?}");
        }
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"approve": {
                "type": "boolean",
                "title": "Approve this order",
                "default": false,
            }},
            "required": ["approve"],
        });
        let started = tokio::time::Instant::now();
        let key = format!("client-approval:{digest}");
        let question = ctx
            .client
            .elicit(&key, neutral::ElicitParams::new(message, schema));
        let asked = tokio::select! {
            biased;
            () = ctx.base.cancellation.cancelled() => {
                self.note_hold_ended(name, digest, HoldEnd::Cancelled, waited_ms(started))
                    .await;
                return Err(called_off(digest).into());
            }
            asked = tokio::time::timeout(Duration::from_millis(MAX_APPROVAL_WAIT_MS), question) => {
                asked
            }
        };
        let unanswered = || {
            ToolFailure::new(
                FailureCode::ApprovalRequired,
                "The client's user did not answer the approval prompt; \
                 an operator may still approve the intent",
            )
            .with_intent(digest)
        };
        let answer = match asked {
            Err(_) => {
                self.note_hold_ended(name, digest, HoldEnd::WindowElapsed, waited_ms(started))
                    .await;
                return Err(unanswered().into());
            }
            Ok(Err(e)) if matches!(e.kind(), McpErrorKind::Timeout) => {
                self.note_hold_ended(name, digest, HoldEnd::WindowElapsed, waited_ms(started))
                    .await;
                return Err(unanswered().into());
            }
            Ok(Err(e)) if e.is_input_required() => {
                return Err(Refusal::Protocol(e));
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "the client cannot be asked to approve");
                return Ok(false);
            }
            Ok(Ok(answer)) => answer,
        };
        if !answer.accepted() || answer.content.get("approve") != Some(&Value::Bool(true)) {
            return Err(
                ToolFailure::not_permitted("The client's user declined the order")
                    .with_intent(digest)
                    .into(),
            );
        }
        let approver = format!("{CLIENT_APPROVER_PREFIX}{}", self.principal.name);
        let expires_at = self.client_approval_expires_at();
        if let Err(e) = self
            .audit
            .approve(&self.principal.name, digest, &approver, expires_at)
            .await
        {
            // A call run again with the same answer finds its approval
            // already recorded.
            let approved = self
                .audit
                .is_approved(&self.principal.name, digest)
                .await
                .unwrap_or(false);
            if !approved {
                return Err(ToolFailure::from(e).with_intent(digest).into());
            }
        }
        Ok(true)
    }

    /// When an approval the client's user gives now lapses (Unix seconds).
    pub(super) fn client_approval_expires_at(&self) -> i64 {
        self.audit.database().clock().now().as_second() + CLIENT_APPROVAL_SECS
    }

    /// Hold for the operator's approval of `digest` and answer with the
    /// policy that has it. The hold ends on whichever comes first: the
    /// approval, the call being called off (its cancellation token, which
    /// turbomcp fires when the client cancels the request, when its session
    /// is closed or expires, and when its connection goes), or the end of
    /// the window `wait`. The last two refuse the order, each saying which,
    /// and leave a [`HOLD_ENDED_EVENT`] in the audit journal.
    ///
    /// The approval is still the operator's: this polls the same durable
    /// store [`effective_policy`](Self::effective_policy) reads, written by
    /// `rustyschwab-admin` or by the authority against a verified operator
    /// subject. Nothing here grants anything, so a session cannot approve
    /// its own intent by waiting for it. The caller has judged that the
    /// approval is the only thing missing; a denial that appears while
    /// waiting is caught when the caller judges again.
    ///
    /// A client that asked for progress is told each second that the call
    /// is still waiting, which lets it keep its own request timeout from
    /// running out on a hold it asked for.
    pub(super) async fn await_approval(
        &self,
        name: &str,
        args: &Value,
        digest: &str,
        wait: Duration,
        ctx: &CallToolContext,
    ) -> Result<PrincipalPolicy, ToolFailure> {
        let started = tokio::time::Instant::now();
        let approved = async {
            loop {
                let effective = self.effective_policy(name, digest).await?;
                match effective.authorize(name, args) {
                    Ok(()) => return Ok::<_, ToolFailure>(effective),
                    Err(f) if f.code == FailureCode::ApprovalRequired => {}
                    Err(other) => return Err(other),
                }
                tokio::time::sleep(APPROVAL_POLL).await;
                ctx.progress
                    .report(
                        started.elapsed().as_secs_f64(),
                        Some(wait.as_secs_f64()),
                        Some("Waiting for an operator to approve this order"),
                    )
                    .await;
            }
        };
        let end = tokio::select! {
            biased;
            () = ctx.base.cancellation.cancelled() => HoldEnd::Cancelled,
            effective = approved => return effective,
            () = tokio::time::sleep(wait) => HoldEnd::WindowElapsed,
        };
        if end == HoldEnd::WindowElapsed {
            // An approval (or delegation change) that landed in the window's
            // last moment counts.
            let effective = self.effective_policy(name, digest).await?;
            match effective.authorize(name, args) {
                Ok(()) => return Ok(effective),
                Err(f) if f.code == FailureCode::ApprovalRequired => {}
                Err(other) => return Err(other),
            }
        }
        self.note_hold_ended(name, digest, end, waited_ms(started))
            .await;
        Err(match end {
            HoldEnd::Cancelled => called_off(digest),
            HoldEnd::WindowElapsed => ToolFailure::new(
                FailureCode::ApprovalRequired,
                format!(
                    "No approval of intent {digest} arrived in the {} ms this call held \
                     for it, so nothing was submitted. An approval given later is not \
                     applied to this call; submit the order again to use it",
                    wait.as_millis()
                ),
            )
            .with_intent(digest),
        })
    }

    /// Leave the [`HOLD_ENDED_EVENT`] for a submission that waited `waited`
    /// ms for approval of `digest` and was not placed.
    async fn note_hold_ended(&self, name: &str, digest: &str, end: HoldEnd, waited: u64) {
        let payload = serde_json::json!({
            "tool": name,
            "intentDigest": digest,
            "reason": end.reason(),
            "waitedMs": waited,
        });
        if let Err(e) = self
            .audit
            .record_event(HOLD_ENDED_EVENT, &self.principal.name, payload)
            .await
        {
            tracing::warn!(error = %e, tool = name, "a hold's end was not audited");
        }
    }

    /// `get_server_status` under this principal: the server's status,
    /// scoped to what this principal may see, with the policy it runs
    /// under.
    async fn get_server_status(&self, args: Value) -> Result<McpResult<ToolResult>, ToolFailure> {
        self.principal.authorize("get_server_status", &args)?;
        Ok(crate::contract::run("get_server_status", async {
            let mut status = self.inner.server_status().await;
            status.scope_to(&self.principal);
            if let (Some(principal), Some(dead_man)) = (status.principal.as_mut(), &self.dead_man) {
                principal.dead_man = Some(dead_man.status());
            }
            if let Some(principal) = status.principal.as_mut() {
                let grant = crate::delegation::stored(&self.audit).await?;
                let now = self.audit.database().clock().now().as_millisecond();
                let mode = crate::delegation::effective(&self.principal, grant.as_ref(), now);
                let delegated = grant.as_ref().filter(|g| g.active(now) && g.mode == mode);
                principal.require_approval = mode != crate::delegation::Mode::Autonomous;
                principal.approval = crate::status::Approval::of(mode, delegated);
            }
            Ok(crate::contract::local(status.into_payload()?))
        })
        .await)
    }

    /// `get_trade_journal` under this principal: its own audit journal for
    /// a permitted account, joined to the venue's orders.
    async fn get_trade_journal(&self, args: Value) -> Result<McpResult<ToolResult>, ToolFailure> {
        self.principal.authorize("get_trade_journal", &args)?;
        Ok(crate::contract::run("get_trade_journal", async {
            let request = crate::journal::Request::parse(args)?;
            let backend = self.inner.backend();
            let page = crate::journal::collect(&self.audit, backend, &self.principal.name, request)
                .await?;
            crate::contract::envelope(backend.source(), page)
        })
        .await)
    }

    /// `get_performance` under this principal: a permitted account's
    /// fills, its options valued at the multipliers the operator verified.
    async fn get_performance(&self, args: Value) -> Result<McpResult<ToolResult>, ToolFailure> {
        self.principal.authorize("get_performance", &args)?;
        Ok(crate::contract::run("get_performance", async {
            let request = crate::performance::Request::parse(args)?;
            crate::performance::collect(
                self.inner.backend(),
                request,
                &self.principal.option_multipliers,
            )
            .await
        })
        .await)
    }
}
