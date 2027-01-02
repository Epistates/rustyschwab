//! The MCP handler that holds one principal to its [`PrincipalPolicy`]:
//! every call is authorized, audited and dispatched here, with the
//! approval holds, the price collar and the daily budget judged around it.
//! The policy itself, and the order review it rests on, are in
//! [`crate::policy`]; this module is reached through
//! [`crate::policy::AuthorizedServer`].
use crate::SchwabMcp;
use crate::backend::Backend;
use crate::contract::{FailureCode, ToolFailure, ToolFailureExt, ToolResult};
use crate::dead_man::{Beacon, Liveness, Reaper};
use crate::guidance;
use crate::policy::{
    CLIENT_APPROVAL_SECS, CLIENT_APPROVER_PREFIX, DEFAULT_CALL_TIMEOUT, MAX_APPROVAL_WAIT_MS,
    PrincipalPolicy, approval_wait, digest, intent_digest, tag_intent,
};
use crate::server::Switches;
use rustyschwab::execution::OrderJournal;
use serde_json::Value;
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use turbomcp::prelude::*;
use turbomcp::{ProtocolVersion, VersionDispatcher};

/// The first top-level argument `tool`'s input schema does not declare.
fn undeclared_argument(tool: &neutral::Tool, args: &Value) -> Option<String> {
    let declared = tool.input_schema.get("properties")?.as_object()?;
    args.as_object()?
        .keys()
        .find(|key| !declared.contains_key(*key))
        .cloned()
}

/// Milliseconds since `started`.
fn waited_ms(started: tokio::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The refusal of a submission whose call was called off before its audit
/// record: nothing was sent.
fn called_off(digest: &str) -> ToolFailure {
    ToolFailure::new(
        FailureCode::Cancelled,
        format!(
            "This call was called off (its client cancelled it, or its session \
             ended) before intent {digest} was submitted; nothing was submitted. An \
             approval given later is not applied to this call; submit the order \
             again to use it"
        ),
    )
    .with_intent(digest)
}

/// Serve `dispatcher` on `transport`, one connection (stdio), until the
/// client disconnects.
pub(crate) async fn serve_pipe<S>(
    dispatcher: VersionDispatcher<S>,
    transport: impl turbomcp::Transport,
) -> Result<(), turbomcp::ProtocolError>
where
    S: McpServerCore + Clone + Send + Sync + 'static,
{
    turbomcp::Server::new(dispatcher).serve(transport).await
}

/// How often a holding submission re-reads the approval store, and tells a
/// client that asked for progress it is still waiting.
const APPROVAL_POLL: Duration = Duration::from_secs(1);

/// The audit event a submission leaves when it waited for an approval and
/// was not placed: `{tool, intentDigest, reason, waitedMs}`, where `reason`
/// is `window_elapsed` or `cancelled`. It is how an operator who approves
/// afterwards learns why nothing happened.
pub const HOLD_ENDED_EVENT: &str = "approval_hold_ended";

/// How far a call has got when everything before its audit record is done.
enum Staged {
    /// It needed no audit record: this is its answer.
    Answered(McpResult<ToolResult>),
    /// It is a write, authorized and ready to be recorded.
    Write(Write),
}

/// A write on the point of its audit record: what [`AuthorizedServer::write`]
/// commits and hands to a task of its own.
struct Write {
    name: String,
    /// As dispatched: a submission carries its tag.
    args: Value,
    digest: String,
    /// The journal scope the record serializes on.
    scope: String,
    /// The audit record's request.
    request: Value,
    /// The one-use approval the record consumes, if approval applied.
    dedup: Option<String>,
}

/// The write a call has handed to a task of its own. A call holds one from
/// the moment the write is spawned, and what the call is told when it runs
/// out of time is read from whether it does.
#[derive(Debug)]
struct Handoff {
    /// The audit record the write settles.
    attempt: String,
    intent: String,
}

/// Pauses a test holds open in the write path, on tokio's paused clock, to
/// put a call's deadline where it wants it. Not in a build.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct Stalls {
    /// After the audit record's commit returns, before the write is handed
    /// off: the call is still inside the commit as far as its limit goes.
    committed: Duration,
    /// In the write, before it runs the tool.
    write: Duration,
    /// After the write has finished, before the call answers.
    answered: Duration,
}

/// Why a submission that waited for its approval was not placed. This is
/// the server's policy: the MCP specification says how a call is cancelled
/// and how long a sender may wait, not what a held order does about either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldEnd {
    /// The approval window ended first.
    WindowElapsed,
    /// The call was called off: its client cancelled it, or the session or
    /// connection it arrived on ended.
    Cancelled,
}

impl HoldEnd {
    /// The `reason` of the [`HOLD_ENDED_EVENT`].
    fn reason(self) -> &'static str {
        match self {
            Self::WindowElapsed => "window_elapsed",
            Self::Cancelled => "cancelled",
        }
    }
}

type CallLimiter = governor::DefaultDirectRateLimiter;

#[derive(Clone)]
pub struct AuthorizedServer {
    pub inner: SchwabMcp,
    pub principal: Arc<PrincipalPolicy>,
    pub audit: OrderJournal,
    calls: Option<Arc<CallLimiter>>,
    notifier: Option<crate::approvals::Notifier>,
    /// Shared by every clone: the principal's dead-man switch, when its
    /// policy sets one (see [`crate::dead_man`]).
    dead_man: Option<Arc<Beacon>>,
    liveness: Liveness,
    /// Shared tracker for local in-flight write tasks.
    active_attempts: crate::journal::ActiveAttempts,
    /// Bounded background activity log writer.
    activity: crate::activity::Recorder,
    /// The longest one call may run; see
    /// [`with_call_timeout`](Self::with_call_timeout).
    call_timeout: Duration,
    #[cfg(test)]
    stalls: Stalls,
}
impl AuthorizedServer {
    /// Bind a principal to its own approval and dispatch journal, kept beside
    /// the backend's own state under the principal's name digest.
    pub fn new(backend: Backend, switches: Switches, policy: PrincipalPolicy) -> Self {
        Self::with_stream_hub(backend, switches, policy, crate::server::StreamHub::new())
    }
    /// As [`new`](Self::new), sharing `hub`'s stream with the other
    /// principals' servers (only one principal may control it).
    pub fn with_stream_hub(
        backend: Backend,
        switches: Switches,
        policy: PrincipalPolicy,
        hub: crate::server::StreamHub,
    ) -> Self {
        Self::with_stream_hub_and_liveness(backend, switches, policy, hub, Liveness::default())
    }
    /// As [`with_stream_hub`](Self::with_stream_hub), arming directly into
    /// `liveness` so reloads do not spawn and immediately retire a throwaway
    /// watcher.
    pub fn with_stream_hub_and_liveness(
        backend: Backend,
        switches: Switches,
        policy: PrincipalPolicy,
        hub: crate::server::StreamHub,
        liveness: Liveness,
    ) -> Self {
        let audit = OrderJournal::with_clock(
            backend
                .trading()
                .principal_journal_path(&digest(policy.name.as_bytes())),
            backend.clock().clone(),
        );
        let calls = policy.max_calls_per_minute.map(|per_minute| {
            let burst = std::num::NonZeroU32::new(per_minute.get().div_ceil(10))
                .unwrap_or(std::num::NonZeroU32::MIN);
            Arc::new(governor::RateLimiter::direct(
                governor::Quota::per_minute(per_minute).allow_burst(burst),
            ))
        });
        let server = Self {
            inner: SchwabMcp::with_stream_hub(backend, switches, hub),
            principal: Arc::new(policy),
            audit,
            calls,
            notifier: None,
            dead_man: None,
            liveness: liveness.clone(),
            active_attempts: crate::journal::ActiveAttempts::new(),
            activity: crate::activity::Recorder::new(),
            call_timeout: DEFAULT_CALL_TIMEOUT,
            #[cfg(test)]
            stalls: Stalls::default(),
        };
        server.armed(liveness, None)
    }
    /// Share `active_attempts` across servers rebuilt by a policy reload.
    #[must_use]
    pub fn with_active_attempts(mut self, active_attempts: crate::journal::ActiveAttempts) -> Self {
        self.active_attempts = active_attempts;
        self
    }
    /// Shared tracker for local in-flight write tasks.
    pub fn active_attempts(&self) -> &crate::journal::ActiveAttempts {
        &self.active_attempts
    }
    /// Register the principal's dead-man switch with `liveness`, which the
    /// servers of one process share so that a policy reload retires the
    /// generation it replaces instead of running a second watcher. Without
    /// this a server arms its own, which is right for one server.
    #[must_use]
    pub fn with_liveness(self, liveness: Liveness) -> Self {
        self.armed(liveness, None)
    }
    /// The registry [`with_liveness`](Self::with_liveness) set.
    pub fn liveness(&self) -> &Liveness {
        &self.liveness
    }
    /// Arm the dead-man switch for `window` instead of the policy's
    /// `dead_man_secs`, which is validated to be too long for a test to wait
    /// out. Not for production use.
    #[doc(hidden)]
    #[must_use]
    pub fn with_dead_man_window(self, window: Duration) -> Self {
        let liveness = self.liveness.clone();
        self.armed(liveness, Some(window))
    }
    /// Arm the switch in `liveness`, replacing any this server had.
    fn armed(mut self, liveness: Liveness, window: Option<Duration>) -> Self {
        if let Some(previous) = self.dead_man.take() {
            previous.retire();
        }
        let window = window.or_else(|| {
            self.principal
                .dead_man_secs
                .map(|secs| Duration::from_secs(secs.get().into()))
        });
        let reaper = Reaper {
            principal: self.principal.clone(),
            audit: self.audit.clone(),
            backend: self.inner.backend().clone(),
            only_removed_from: None,
            only_account: None,
        };
        self.dead_man = liveness.arm(reaper, window);
        self.liveness = liveness;
        self
    }
    /// Tell operators through `notifier` when an intent of this principal
    /// first needs their approval.
    #[must_use]
    pub fn with_approval_notifier(mut self, notifier: Option<crate::approvals::Notifier>) -> Self {
        self.notifier = notifier;
        self
    }
    /// Answer a call still running after `limit` instead of letting it hang
    /// ([`DEFAULT_CALL_TIMEOUT`] unless set). Before its audit record a call
    /// that runs out of time is `timeout` and has sent nothing; once its
    /// write is handed off the answer is `reconciliation_required` and the
    /// write runs on to its outcome, which the journal records. The limit
    /// does not interrupt the record's commit between the two.
    #[must_use]
    pub fn with_call_timeout(mut self, limit: Duration) -> Self {
        self.call_timeout = limit;
        self
    }
    /// The limit [`with_call_timeout`](Self::with_call_timeout) set.
    pub fn call_timeout(&self) -> Duration {
        self.call_timeout
    }
    /// The MCP dispatcher for this principal alone. Resources and prompts
    /// are registered only when the principal is offered them, so the
    /// capabilities it is told agree with what it can use.
    pub fn dispatcher(self) -> VersionDispatcher<Self> {
        let guidance = self.offers_guidance();
        let builder = ServerBuilder::new(self).with_tools();
        if guidance {
            builder.with_resources().with_prompts().build()
        } else {
            builder.build()
        }
    }
    /// Whether this principal is offered the order-spec resource and the
    /// `propose_trade` prompt: it holds a tool they are about.
    pub fn offers_guidance(&self) -> bool {
        let audience = self.audience();
        audience.offers_resource(guidance::ORDER_SPEC_URI)
            || audience.offers_prompt(guidance::PROPOSE_TRADE)
    }
    /// Serve this principal over stdio until the client disconnects.
    pub async fn run_stdio(self) -> Result<(), turbomcp::ProtocolError> {
        serve_pipe(self.dispatcher(), stdio()).await
    }
    /// Serve this principal on `transport` as [`run_stdio`](Self::run_stdio)
    /// serves stdio: for tests, over an in-memory connection.
    #[doc(hidden)]
    pub async fn run_on(
        self,
        transport: impl turbomcp::Transport,
    ) -> Result<(), turbomcp::ProtocolError> {
        serve_pipe(self.dispatcher(), transport).await
    }
    /// After the client has gone, wait for the principal's dead-man switch
    /// to fire, or for another process to take over its watch; return at
    /// once without a switch. See [`Beacon::outlive_client`].
    pub async fn outlive_client(&self) {
        if let Some(beacon) = &self.dead_man {
            beacon.outlive_client().await;
        }
    }
    /// Call tool `name` with `arguments` in process, as a client with no
    /// elicitation channel would on the current protocol revision: for the
    /// evaluation harness and for tests.
    pub async fn call(&self, name: &str, arguments: Value) -> McpResult<ToolResult> {
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            _ => serde_json::Map::new(),
        };
        let ctx = CallToolContext::new(RequestContext::default());
        WithTools::call_tool(self, &ctx, neutral::CallToolParams::new(name, arguments)).await
    }
    /// The notifier [`with_approval_notifier`](Self::with_approval_notifier) set.
    pub fn approval_notifier(&self) -> Option<&crate::approvals::Notifier> {
        self.notifier.as_ref()
    }
}
impl std::fmt::Debug for AuthorizedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedServer")
            .field("principal", &self.principal.name)
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}
/// Why a dispatch did not reach its tool: a refusal the model reads as a
/// tool result, or a protocol outcome the transport must carry as is (an
/// elicitation suspending the call until the client answers).
enum Refusal {
    Failure(ToolFailure),
    Protocol(McpError),
}
impl From<ToolFailure> for Refusal {
    fn from(failure: ToolFailure) -> Self {
        Self::Failure(failure)
    }
}

impl McpServerCore for AuthorizedServer {
    /// The inner server's identity with the execution mode in its title, so
    /// a client sees `paper` during discovery, before any tool call.
    fn server_info(&self) -> Implementation {
        let mode = self.inner.backend().mode();
        let mut info = self.inner.server_info();
        info.title = Some(format!("Schwab MCP ({mode})"));
        info
    }
    fn supported_versions(&self) -> &'static [ProtocolVersion] {
        self.inner.supported_versions()
    }
    fn instructions(&self) -> Option<String> {
        let mode = self.inner.backend().mode();
        let guidance = self.inner.instructions().unwrap_or_default();
        Some(format!("Execution mode: {mode}. {guidance}"))
    }
}
impl WithTools for AuthorizedServer {
    /// Every tool the server has, granted or not: the dispatcher answers a
    /// tool it cannot look up as unknown, and one that exists but is not
    /// granted must reach [`call_tool`](Self::call_tool) to be refused as
    /// `not_permitted`, a result the model can read. The list is filtered.
    async fn lookup_tool(
        &self,
        ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<Arc<neutral::Tool>>> {
        self.inner.lookup_tool(ctx, name).await
    }
    async fn list_tools(
        &self,
        ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let mut page = self.inner.list_tools(ctx, params).await?;
        page.tools
            .retain(|tool| self.principal.tools.contains(&tool.name));
        Ok(page)
    }
    /// Every call, answered or refused, is also noted in the principal's
    /// activity log for whoever follows the agent live (the `activity`
    /// module).
    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<ToolResult> {
        let started = Instant::now();
        let name = params.name.clone();
        let arguments = Value::Object(params.arguments.clone());
        let result = self.answer(ctx, params).await;
        self.activity.note(
            &self.audit,
            &self.principal.name,
            &name,
            arguments,
            &result,
            started.elapsed(),
        );
        result
    }
}
impl AuthorizedServer {
    /// [`call_tool`](WithTools::call_tool) without the activity note, held
    /// to the call's limit.
    ///
    /// The limit bounds the two waits a call has: everything before its
    /// audit record ([`stage`](Self::stage)), and the wait for a write
    /// handed to its own task ([`write`](Self::write)). It is not applied
    /// around the record's commit, which is never abandoned halfway. What a
    /// call out of time is told comes from `handoff`, which
    /// [`hand_off`](Self::hand_off) sets as it spawns the write: never from
    /// which wait happened to be cut.
    async fn answer(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<ToolResult> {
        // Any call, even a denied or unknown one, shows the principal is
        // alive; the guard also keeps it so for as long as the call runs.
        let _alive = self.dead_man.as_ref().map(Beacon::call);
        let deadline = tokio::time::Instant::now() + self.call_timeout;
        let handoff = OnceLock::new();
        let write = match tokio::time::timeout_at(deadline, self.stage(ctx, &params)).await {
            Err(_) => return Ok(self.out_of_time(&handoff).into_result()),
            Ok(staged) => match staged? {
                Staged::Answered(result) => return result,
                Staged::Write(write) => write,
            },
        };
        match self.write(write, ctx, deadline, &handoff).await {
            Ok(result) => result,
            Err(failure) => Ok(failure.into_result()),
        }
    }

    /// What a call that reached its limit is told, read from what it has
    /// handed off. Only a call that handed nothing off sent nothing; one
    /// that did is told to reconcile the attempt, which runs on.
    fn out_of_time(&self, handoff: &OnceLock<Handoff>) -> ToolFailure {
        let limit = self.call_timeout.as_secs();
        match handoff.get() {
            None => ToolFailure::new(
                FailureCode::Timeout,
                format!(
                    "The call ran past the server's limit of {limit} s before anything \
                     was sent; nothing was submitted"
                ),
            ),
            Some(handed) => ToolFailure::new(
                FailureCode::ReconciliationRequired,
                format!(
                    "The call ran past the server's limit of {limit} s with its \
                     submission under way. The submission runs on to its outcome; read \
                     it from the order state or the trade journal, and never resubmit"
                ),
            )
            .with_intent(handed.intent.clone())
            .with_attempt(handed.attempt.clone()),
        }
    }

    /// Everything a call does before its audit record: the answer itself
    /// for a call that needs none, or the write ready to be recorded.
    async fn stage(
        &self,
        ctx: &CallToolContext,
        params: &neutral::CallToolParams,
    ) -> McpResult<Staged> {
        let name = params.name.as_str();
        let args = Value::Object(params.arguments.clone());
        let answered = |failure: ToolFailure| Ok(Staged::Answered(Ok(failure.into_result())));
        // The dispatcher answers a tool that does not exist before this runs;
        // a direct caller gets a protocol error. One that exists but is not
        // granted is a `not_permitted` result the model can read.
        let listing = ListToolsContext::new(ctx.base.clone());
        let Some(tool) = self.inner.lookup_tool(&listing, name.to_owned()).await? else {
            return Err(McpError::tool_not_found(name));
        };
        if let Some(calls) = &self.calls
            && calls.check().is_err()
        {
            return answered(ToolFailure::new(
                FailureCode::RateLimited,
                "This principal's tool-call rate limit is reached; call again shortly",
            ));
        }
        // A write's arguments are digested and journaled as sent: one its
        // schema does not declare would change the digest (and defeat the
        // duplicate check) while the tool ignores it.
        if matches!(name, "place_order" | "replace_order" | "cancel_order")
            && let Some(unknown) = undeclared_argument(&tool, &args)
        {
            return answered(ToolFailure::invalid_arguments(format!(
                "{name} takes no argument `{unknown}`"
            )));
        }
        match self.dispatch(name, args, ctx).await {
            Ok(staged) => Ok(staged),
            Err(Refusal::Failure(failure)) => answered(failure),
            Err(Refusal::Protocol(error)) => Err(error),
        }
    }

    /// Commit `write`'s audit record, hand the write to a task of its own
    /// and wait for it until the call's `deadline`.
    ///
    /// From the audit record on, a client that cancels, disconnects or
    /// times out abandons only the answer: the record still reaches its
    /// outcome rather than blocking every later submission of this
    /// principal. The call's limit is the same. It ends the wait, never the
    /// write, and it does not interrupt the commit: a call whose deadline
    /// passes while its record is being written still hands the write off,
    /// and is told to reconcile it as soon as the commit returns.
    async fn write(
        &self,
        write: Write,
        ctx: &CallToolContext,
        deadline: tokio::time::Instant,
        handoff: &OnceLock<Handoff>,
    ) -> Result<McpResult<ToolResult>, ToolFailure> {
        let Write {
            name,
            args,
            digest,
            scope,
            request,
            dedup,
        } = write;
        // The refusal says which: a consumed approval or reused tag is a
        // duplicate, an unresolved earlier submission needs
        // reconciliation, and a lapsed approval needs a new one.
        let consumes_approval = dedup.is_some();
        let attempt = self
            .audit
            .begin_once(&scope, &name, request, dedup)
            .await
            .map_err(|e| ToolFailure::from(e).with_intent(digest.clone()))?;
        let guard = self.active_attempts.track(attempt.clone());
        #[cfg(test)]
        tokio::time::sleep(self.stalls.committed).await;
        let record = Handoff {
            attempt,
            intent: digest,
        };
        let audited = self.hand_off(
            handoff,
            record,
            guard,
            consumes_approval,
            name,
            args,
            ctx.clone(),
        );
        let finished = async {
            let joined = audited.await;
            #[cfg(test)]
            tokio::time::sleep(self.stalls.answered).await;
            joined
        };
        match tokio::time::timeout_at(deadline, finished).await {
            Ok(joined) => joined.map_err(|e| ToolFailure::internal("Dispatch task failed", e))?,
            Err(_) => Err(self.out_of_time(handoff)),
        }
    }

    /// Spawn the write whose audit record is `record` and note in `handoff`
    /// that the call has handed it off. Not `async`, so nothing can come
    /// between the two: a write is under way exactly when `handoff` is set.
    #[allow(clippy::too_many_arguments)]
    fn hand_off(
        &self,
        handoff: &OnceLock<Handoff>,
        record: Handoff,
        guard: crate::journal::AttemptGuard,
        consumes_approval: bool,
        name: String,
        args: Value,
        ctx: CallToolContext,
    ) -> tokio::task::JoinHandle<Result<McpResult<ToolResult>, ToolFailure>> {
        let audit_id = (record.attempt.clone(), consumes_approval);
        let handed = handoff.set(record);
        debug_assert!(handed.is_ok(), "a call hands off one write");
        let detached_alive = self.dead_man.as_ref().map(Beacon::call);
        let this = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let result = this.audited(&name, args, &ctx, audit_id).await;
            if let Some(alive) = detached_alive {
                let beacon = alive.beacon();
                let was_retired = beacon.was_retired();
                let reaper = beacon.reaper().clone();
                let window = beacon.window();
                drop(alive);
                if was_retired {
                    this.liveness.sweep_after_retired_write(reaper, window);
                }
            }
            result
        })
    }
}
impl WithResources for AuthorizedServer {
    /// Resources and prompts follow the tools they are about: a principal
    /// without an order tool is shown neither.
    async fn list_resources(
        &self,
        ctx: &ListResourcesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        let audience = self.audience();
        let mut page = self.inner.list_resources(ctx, params).await?;
        page.resources
            .retain(|resource| audience.offers_resource(&resource.uri));
        Ok(page)
    }
    async fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        if !self.audience().offers_resource(&params.uri) {
            return Err(McpError::resource_not_found(params.uri));
        }
        self.inner.read_resource(ctx, params).await
    }
}
impl WithPrompts for AuthorizedServer {
    async fn list_prompts(
        &self,
        ctx: &ListPromptsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        let audience = self.audience();
        let mut page = self.inner.list_prompts(ctx, params).await?;
        page.prompts
            .retain(|prompt| audience.offers_prompt(&prompt.name));
        Ok(page)
    }
    /// The workflow is rendered for this principal's tools and switches,
    /// and only for an account it holds: a prompt that named another
    /// account would send the model to tools that refuse it.
    async fn get_prompt(
        &self,
        _ctx: &GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        if !self.audience().offers_prompt(&params.name) {
            return Err(McpError::invalid_params(format!(
                "Unknown prompt: {}",
                params.name
            )));
        }
        let arguments = serde_json::to_value(&params.arguments)
            .map_err(|e| McpError::internal(e.to_string()))?;
        let proposal = guidance::Proposal::parse(Some(arguments))?;
        if !self.principal.grants_account(&proposal.account_hash) {
            return Err(McpError::permission_denied(
                "Account not authorized for this principal",
            ));
        }
        Ok(guidance::propose_trade(&self.audience(), &proposal))
    }
}

mod dispatch;

#[cfg(test)]
mod tests;
