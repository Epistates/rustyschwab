//! The MCP handler that holds one principal to its [`PrincipalPolicy`]:
//! every call is authorized, audited and dispatched here, with the
//! approval holds, the price collar and the daily budget judged around it.
//! The policy itself, and the order review it rests on, are in
//! [`crate::policy`]; this module is reached through
//! [`crate::policy::AuthorizedServer`].
use crate::SchwabMcp;
use crate::backend::Backend;
use crate::contract::{FailureCode, ToolFailure, ToolResult};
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
            liveness: Liveness::default(),
            call_timeout: DEFAULT_CALL_TIMEOUT,
            #[cfg(test)]
            stalls: Stalls::default(),
        };
        let liveness = server.liveness.clone();
        server.armed(liveness, None)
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
        crate::activity::note(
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
        #[cfg(test)]
        tokio::time::sleep(self.stalls.committed).await;
        let record = Handoff {
            attempt,
            intent: digest,
        };
        let audited = self.hand_off(handoff, record, consumes_approval, name, args, ctx.clone());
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
    fn hand_off(
        &self,
        handoff: &OnceLock<Handoff>,
        record: Handoff,
        consumes_approval: bool,
        name: String,
        args: Value,
        ctx: CallToolContext,
    ) -> tokio::task::JoinHandle<Result<McpResult<ToolResult>, ToolFailure>> {
        let audit_id = (record.attempt.clone(), consumes_approval);
        let handed = handoff.set(record);
        debug_assert!(handed.is_ok(), "a call hands off one write");
        let this = self.clone();
        tokio::spawn(async move { this.audited(&name, args, &ctx, audit_id).await })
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
impl AuthorizedServer {
    fn audience(&self) -> guidance::Audience<'_> {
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
    async fn dispatch(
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
        let approval_applies = effective.approval_applies(name, &args);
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
                    self.await_approval(name, &digest, wait, ctx).await?
                };
                effective.authorize(name, &args)?;
                // The market may have moved while the approver decided.
                self.check_collar(&args).await?;
                Some(waited_ms(started))
            }
        };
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
    async fn audited(
        &self,
        name: &str,
        args: Value,
        ctx: &CallToolContext,
        (id, consumed_approval): (String, bool),
    ) -> Result<McpResult<ToolResult>, ToolFailure> {
        #[cfg(test)]
        tokio::time::sleep(self.stalls.write).await;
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
        crate::guardrails::check_collar(&self.principal, self.inner.backend().trading(), args)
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
            let _ = write!(message, "\nThe model's reason, in its words: {rationale:?}");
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
            Err(_) | Ok(Err(McpError::Timeout(_))) => {
                self.note_hold_ended(name, digest, HoldEnd::WindowElapsed, waited_ms(started))
                    .await;
                return Err(unanswered().into());
            }
            Ok(Err(McpError::InputRequired)) => {
                return Err(Refusal::Protocol(McpError::InputRequired));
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
    fn client_approval_expires_at(&self) -> i64 {
        self.audit.database().clock().now().timestamp() + CLIENT_APPROVAL_SECS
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
    async fn await_approval(
        &self,
        name: &str,
        digest: &str,
        wait: Duration,
        ctx: &CallToolContext,
    ) -> Result<PrincipalPolicy, ToolFailure> {
        let started = tokio::time::Instant::now();
        let approved = async {
            loop {
                let effective = self.effective_policy(name, digest).await?;
                if effective.approved_intents.contains(digest) {
                    return Ok::<_, ToolFailure>(effective);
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
            // An approval that landed in the window's last moment counts.
            let effective = self.effective_policy(name, digest).await?;
            if effective.approved_intents.contains(digest) {
                return Ok(effective);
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
                let now = self.audit.database().clock().now().timestamp_millis();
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
            Ok(crate::contract::envelope(backend.source(), page))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::tests::{order, policy};
    use crate::policy::{INTENT_TAG_PREFIX, intent_tag};
    /// A hold is bounded, opt-in, and only ever for the approval.
    #[tokio::test]
    async fn a_submission_holds_for_the_operator_and_for_nothing_else() {
        let wait = |value: Value| approval_wait(&serde_json::json!({"wait_ms": value}));
        assert!(approval_wait(&serde_json::json!({})).unwrap().is_none());
        assert!(wait(Value::Null).unwrap().is_none());
        assert!(wait(0.into()).unwrap().is_none());
        assert_eq!(
            wait(MAX_APPROVAL_WAIT_MS.into()).unwrap(),
            Some(Duration::from_millis(MAX_APPROVAL_WAIT_MS))
        );
        for over in [
            (MAX_APPROVAL_WAIT_MS + 1).into(),
            (-1).into(),
            "soon".into(),
        ] {
            assert_eq!(
                wait(over).unwrap_err().code,
                FailureCode::InvalidArguments,
                "wait_ms must be a bounded number of milliseconds"
            );
        }

        let (_dir, server) = authorized_as(
            Switches {
                trading: true,
                cancel: true,
            },
            policy(),
        );
        let ctx = crate::testing::call_context();
        let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
        let digest = intent_digest("place_order", &args);

        // An unapproved intent is still denied when the hold runs out, and
        // the hold is what was asked for, not what the operator takes.
        let started = Instant::now();
        let unapproved = server
            .await_approval("place_order", &digest, Duration::from_millis(0), &ctx)
            .await
            .unwrap_err();
        assert_eq!(unapproved.code, FailureCode::ApprovalRequired);
        assert_eq!(unapproved.intent_digest.as_deref(), Some(digest.as_str()));
        assert!(started.elapsed() < Duration::from_secs(1));

        // A denial only the caller can fix never holds, however long it asked.
        let mut oversized = args.clone();
        oversized["order"]["orderLegCollection"][0]["quantity"] = "3".into();
        oversized["wait_ms"] = MAX_APPROVAL_WAIT_MS.into();
        let started = Instant::now();
        let Err(Refusal::Failure(denied)) = server.dispatch("place_order", oversized, &ctx).await
        else {
            panic!("a risk denial is a failure the model reads");
        };
        assert_eq!(denied.code, FailureCode::RiskDenied);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "held on a denial"
        );
        assert!(server.audit.records().await.unwrap().is_empty());

        // An approval that lands while the call holds is picked up.
        let approving = server.audit.clone();
        let landing = digest.clone();
        tokio::spawn(async move {
            approving
                .approve(
                    "desk",
                    &landing,
                    "operator",
                    chrono::Utc::now().timestamp() + 60,
                )
                .await
                .unwrap();
        });
        let approved = server
            .await_approval("place_order", &digest, Duration::from_secs(10), &ctx)
            .await
            .unwrap();
        assert!(approved.approved_intents.contains(&digest));
    }
    /// A desk whose `cancel_order` reaches its audit record and is then
    /// refused by the server's cancel switch, without a network: a write
    /// that runs to an outcome. Its calls are limited to ten seconds.
    fn writing_desk(stalls: Stalls) -> (tempfile::TempDir, AuthorizedServer) {
        let switches = Switches {
            trading: false,
            cancel: false,
        };
        let (dir, mut server) = authorized_as(switches, policy());
        server.call_timeout = Duration::from_secs(10);
        server.stalls = stalls;
        (dir, server)
    }
    /// What the model reads from a `cancel_order` on `server`, and how long
    /// the call took.
    async fn cancel(server: &AuthorizedServer) -> (Value, Duration) {
        let started = tokio::time::Instant::now();
        let args = serde_json::json!({"account_hash": "A", "order_id": "9"});
        let result = crate::testing::call_tool(server, "cancel_order", args)
            .await
            .unwrap();
        (crate::testing::reading(&result), started.elapsed())
    }
    /// A call that runs out of time with its write handed off is told to
    /// reconcile that attempt, whichever wait the limit cut: the write
    /// itself, or anything the call still does after it. The write runs to
    /// its outcome.
    #[tokio::test(start_paused = true)]
    async fn a_call_out_of_time_after_its_write_is_handed_off_is_told_to_reconcile() {
        // The write is still running at the limit.
        let (_dir, server) = writing_desk(Stalls {
            write: Duration::from_secs(30),
            ..Stalls::default()
        });
        let (late, took) = cancel(&server).await;
        assert_eq!(took, Duration::from_secs(10));
        assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
        let records = server.audit.records().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
        assert_eq!(
            late["error"]["intentDigest"],
            records[0].request["intentDigest"]
        );
        assert!(records[0].outcome.is_none(), "the write is under way");
        tokio::time::sleep(Duration::from_secs(30)).await;
        let records = server.audit.records().await.unwrap();
        assert!(records[0].outcome.is_some(), "the write ran to its outcome");

        // The write has finished and the call is held up afterwards: the
        // answer is still about the attempt, never "nothing was sent".
        let (_dir, server) = writing_desk(Stalls {
            answered: Duration::from_secs(30),
            ..Stalls::default()
        });
        let (late, took) = cancel(&server).await;
        assert_eq!(took, Duration::from_secs(10));
        assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
        let records = server.audit.records().await.unwrap();
        assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
        assert!(records[0].outcome.is_some());
    }
    /// The limit does not interrupt an audit record's commit. A call whose
    /// deadline passes inside it still hands the write off, and is then told
    /// to reconcile the attempt the journal holds: never that nothing was
    /// sent.
    #[tokio::test(start_paused = true)]
    async fn a_call_out_of_time_inside_its_audit_commit_still_hands_the_write_off() {
        let (_dir, server) = writing_desk(Stalls {
            committed: Duration::from_secs(30),
            ..Stalls::default()
        });
        let (late, took) = cancel(&server).await;
        assert_eq!(
            took,
            Duration::from_secs(30),
            "answered as the commit returns"
        );
        assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
        let records = server.audit.records().await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
        // The journal agrees: the attempt exists, and its write finishes.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let records = server.audit.records().await.unwrap();
        assert!(records[0].outcome.is_some(), "the write ran to its outcome");
    }
    /// A call that runs out of time before its audit record has handed
    /// nothing off, and nothing is recorded or sent for it afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_call_out_of_time_before_its_audit_record_has_sent_nothing() {
        let (_dir, mut server) = authorized_as(
            Switches {
                trading: true,
                cancel: true,
            },
            policy(),
        );
        server.call_timeout = Duration::from_secs(10);
        let started = tokio::time::Instant::now();
        let args = serde_json::json!({
            "account_hash": "A", "order": order("2".into()), "wait_ms": MAX_APPROVAL_WAIT_MS,
        });
        let result = crate::testing::call_tool(&server, "place_order", args)
            .await
            .unwrap();
        let late = crate::testing::reading(&result);
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(late["error"]["code"], "timeout", "{late}");
        assert!(late["error"].get("attemptId").is_none(), "{late}");
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(server.audit.records().await.unwrap().is_empty());
    }
    /// `check_order` is judged under the principal, durable approvals
    /// included, reports every reason at once, and audits nothing.
    #[tokio::test]
    async fn check_order_reports_the_principal_verdict_without_dispatching() {
        let (_dir, server) = authorized();
        let verdict = |result: McpResult<ToolResult>| {
            let result = result.unwrap();
            assert!(!result.is_error, "{result:?}");
            serde_json::from_str::<Value>(crate::contract::first_text(&result).unwrap()).unwrap()
        };
        let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
        let placement = intent_digest("place_order", &args);
        let pending =
            verdict(crate::testing::call_tool(&server, "check_order", args.clone()).await);
        assert_eq!(pending["allowed"], false);
        let codes = |v: &Value| {
            v["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["code"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        // Approval first, then the trading switch, which tests leave off.
        assert_eq!(codes(&pending), ["approval_required", "not_permitted"]);
        assert_eq!(pending["reasons"][0]["intentDigest"], placement);
        assert_eq!(pending["intentDigest"], placement);
        assert_eq!(pending["tag"], intent_tag(&placement));
        assert_eq!(
            pending["exposure"],
            serde_json::json!({"quantity":"2","notional":"100"})
        );
        assert_eq!(
            pending["limits"],
            serde_json::json!({"maxQuantity":"2","maxNotional":"100"})
        );
        assert_eq!(pending["requiresApproval"], true);
        assert_eq!(pending["approved"], false);
        assert_eq!(pending["tradingEnabled"], false);

        server
            .audit
            .approve(
                "desk",
                &placement,
                "operator",
                chrono::Utc::now().timestamp() + 60,
            )
            .await
            .unwrap();
        let approved =
            verdict(crate::testing::call_tool(&server, "check_order", args.clone()).await);
        assert_eq!(approved["approved"], true);
        assert_eq!(codes(&approved), ["not_permitted"]);
        assert!(server.audit.records().await.unwrap().is_empty());

        // A submission refused before sending leaves the one-use approval
        // unspent, so it goes through once trading is switched on.
        let refused = crate::testing::call_tool(&server, "place_order", args.clone())
            .await
            .unwrap();
        assert_eq!(
            refused.structured_content.unwrap()["error"]["code"],
            "not_permitted"
        );
        assert!(server.audit.records().await.unwrap().is_empty());
        assert!(server.audit.is_approved("desk", &placement).await.unwrap());

        // An `order_id` makes it a replacement, which this principal lacks.
        let mut replacing = args.clone();
        replacing["order_id"] = "1".into();
        let replacement =
            verdict(crate::testing::call_tool(&server, "check_order", replacing).await);
        assert_eq!(
            replacement["intentDigest"],
            intent_digest(
                "replace_order",
                &serde_json::json!({"account_hash":"A","order_id":"1","order":order("2".into())})
            )
        );
        assert_eq!(
            codes(&replacement),
            ["not_permitted", "approval_required", "not_permitted"]
        );
        // The operator's queue holds what this principal could spend: the
        // placement it holds the tool for, not the replacement it lacks.
        let queued = server.audit.intents(None, 0, 10).await.unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0].tool, "place_order");

        // The tool's own arguments are the caller's problem, not a verdict.
        let denied = crate::testing::call_tool(
            &server,
            "check_order",
            serde_json::json!({"account_hash":"B","order":order("2".into())}),
        )
        .await
        .unwrap();
        assert!(denied.is_error);
        assert_eq!(
            denied.structured_content.unwrap()["error"]["code"],
            "not_permitted"
        );
        let malformed = crate::testing::call_tool(
            &server,
            "check_order",
            serde_json::json!({"account_hash":"A","order":{"orderType":"LIMIT"}}),
        )
        .await
        .unwrap();
        assert!(malformed.is_error);
        assert_eq!(
            malformed.structured_content.unwrap()["error"]["code"],
            "invalid_arguments"
        );
    }
    /// The status a principal sees carries its own policy, and an operator
    /// halt shows up as inadmissible trading whose reason a scoped
    /// principal is not told.
    #[tokio::test]
    async fn server_status_carries_the_principal_and_the_halt() {
        let (_dir, server) = authorized();
        let denied = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
            .await
            .unwrap();
        assert!(denied.is_error, "not in the tool allowlist");
        assert_eq!(
            denied.structured_content.unwrap()["error"]["code"],
            "not_permitted"
        );

        let mut policy = policy();
        policy.tools.insert("get_server_status".into());
        let server = AuthorizedServer::new(
            server.inner.backend().clone(),
            Switches::default(),
            policy.clone(),
        );
        server
            .inner
            .backend()
            .trading()
            .halt_submissions("desk review", "operator")
            .await
            .unwrap();
        let result = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
            .await
            .unwrap();
        assert!(!result.is_error, "{result:?}");
        let status: Value =
            serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
        assert_eq!(status["principal"]["name"], "desk");
        assert_eq!(status["principal"]["accounts"], serde_json::json!(["A"]));
        assert_eq!(status["principal"]["maxQuantity"], "2");
        assert_eq!(status["principal"]["requireApproval"], true);
        let tools = status["principal"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t == "place_order"), "{tools:?}");
        assert!(tools.windows(2).all(|w| w[0].as_str() < w[1].as_str()));
        // The halt is visible; the operator's words, which a control writes
        // with another account's equity, loss and cap, are not.
        assert_eq!(
            status["trading"]["operatorHalt"],
            crate::status::HALT_WITHHELD
        );
        assert_eq!(status["trading"]["admissible"], false);
        assert_eq!(status["readiness"]["tradingReady"], false);

        // A principal granted every account is operator-grade and reads it.
        let mut all = policy.clone();
        all.tools.insert("get_server_status".into());
        all.accounts.clear();
        all.all_accounts = true;
        let server =
            AuthorizedServer::new(server.inner.backend().clone(), Switches::default(), all);
        let result = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
            .await
            .unwrap();
        let status: Value =
            serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
        assert_eq!(status["trading"]["operatorHalt"], "desk review");
    }
    /// A server whose token file and journal live in the returned
    /// directory, which removes them when the test drops it.
    fn authorized() -> (tempfile::TempDir, AuthorizedServer) {
        authorized_as(Switches::default(), policy())
    }
    fn authorized_as(
        switches: Switches,
        policy: PrincipalPolicy,
    ) -> (tempfile::TempDir, AuthorizedServer) {
        authorized_on(switches, policy, Arc::new(rustyschwab::clock::SystemClock))
    }
    /// A live server dates what it keeps by its client's clock: the
    /// backend's now, the principal's audit records, and the end of an
    /// approval the client's user gives.
    #[tokio::test]
    async fn a_live_server_dates_what_it_keeps_by_its_clients_clock() {
        use rustyschwab::clock::ManualClock;
        let start = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        let (_dir, server) = authorized_on(
            Switches::default(),
            policy(),
            Arc::new(ManualClock::new(start)),
        );
        assert_eq!(server.inner.backend().now().await.unwrap(), start);
        assert_eq!(
            server.client_approval_expires_at(),
            start.timestamp() + CLIENT_APPROVAL_SECS
        );
        let id = server
            .audit
            .begin_once("desk", "get_quotes", serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(
            server.audit.record(&id).await.unwrap().unwrap().created_at,
            start.timestamp_millis()
        );
    }
    /// `get_server_status` reports the client's clock as the server's time,
    /// and a delegation in force until the millisecond before it ends.
    #[tokio::test]
    async fn the_status_judges_a_delegation_by_the_clients_clock() {
        use rustyschwab::clock::ManualClock;
        let start = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        let clock = Arc::new(ManualClock::new(start));
        let desk: PrincipalPolicy = serde_json::from_value(serde_json::json!({
            "name": "desk", "token_sha256": "a".repeat(64),
            "tools": ["get_server_status", "place_order"], "accounts": ["A"],
            "max_quantity": "2", "max_notional": "100", "price_collar_bps": 500,
            "require_approval": true, "max_delegation": {"mode": "autonomous"}}))
        .unwrap();
        let (_dir, server) = authorized_on(Switches::default(), desk.clone(), clock.clone());
        let until = start.timestamp_millis() + 1;
        crate::delegation::grant(
            &server.audit,
            &desk,
            crate::delegation::Mode::Autonomous,
            Some(until),
            "ops",
        )
        .await
        .unwrap();
        for (at, needs_approval) in [(until - 1, false), (until, true), (until + 1, true)] {
            clock.set(chrono::DateTime::from_timestamp_millis(at).unwrap());
            let result =
                crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
                    .await
                    .unwrap();
            let status: Value =
                serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
            assert_eq!(status["serverTime"]["epochMs"], at, "at {at}");
            assert_eq!(
                status["principal"]["requireApproval"], needs_approval,
                "at {at}"
            );
        }
    }
    /// [`authorized_as`], its client and state on `clock`.
    fn authorized_on(
        switches: Switches,
        policy: PrincipalPolicy,
        clock: Arc<dyn rustyschwab::clock::Clock>,
    ) -> (tempfile::TempDir, AuthorizedServer) {
        let dir = tempfile::tempdir().unwrap();
        let client = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "k".repeat(32),
                    app_secret: "s".repeat(16),
                    token_store_kind: rustyschwab::auth::TokenStoreKind::File,
                    tokens_file: dir.path().join("tokens.json"),
                    ..Default::default()
                })
                .streaming(None)
                .clock(clock)
                .build()
                .unwrap(),
        )
        .unwrap();
        let server = AuthorizedServer::new(Backend::Live(Arc::new(client)), switches, policy);
        (dir, server)
    }
    /// Denials reach the model as `isError` results it can read, never as
    /// JSON-RPC errors, and carry the code and intent digest it needs next.
    #[tokio::test]
    async fn denials_are_structured_tool_results() {
        let (_dir, server) = authorized();
        let error = |result: McpResult<ToolResult>| {
            let result = result.expect("denial is a tool result");
            assert!(result.is_error);
            let text: Value =
                serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
            let body = result.structured_content.unwrap();
            assert_eq!(text, body);
            body["error"].clone()
        };
        let unlisted = error(
            crate::testing::call_tool(&server, "get_quote", serde_json::json!({"symbol":"AAPL"}))
                .await,
        );
        assert_eq!(unlisted["code"], "not_permitted");
        assert_eq!(unlisted["retryable"], false);
        assert_eq!(unlisted["disposition"], "not_permitted");
        let foreign = error(
            crate::testing::call_tool(
                &server,
                "get_account",
                serde_json::json!({"account_hash":"B","include_positions":false}),
            )
            .await,
        );
        assert_eq!(foreign["code"], "not_permitted");
        let args = serde_json::json!({"account_hash":"A","order":{"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"50","orderLegCollection":[{"quantity":"2","instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]}});
        let pending = error(crate::testing::call_tool(&server, "place_order", args.clone()).await);
        assert_eq!(pending["code"], "approval_required");
        assert_eq!(pending["disposition"], "ask_operator");
        assert_eq!(pending["intentDigest"], intent_digest("place_order", &args));
        // Recorded so the operator can review the order, not a bare digest.
        let awaiting = server.audit.intents(None, 0, 10).await.unwrap();
        assert_eq!(awaiting.len(), 1);
        assert_eq!(awaiting[0].digest, intent_digest("place_order", &args));
        assert!(
            crate::approvals::describe(&awaiting[0].tool, &awaiting[0].arguments)
                .contains("BUY 2 AAPL LIMIT @ 50")
        );
        // Arguments the macro cannot extract are normalized into the contract.
        let malformed = error(
            crate::testing::call_tool(
                &server,
                "stream_snapshot",
                serde_json::json!({"service": "NOT_A_SERVICE"}),
            )
            .await,
        );
        assert_eq!(malformed["code"], "invalid_arguments");
        // A write's undeclared argument would change its digest unseen.
        let mut padded = args.clone();
        padded["nonce"] = "x".into();
        let padded = error(crate::testing::call_tool(&server, "place_order", padded).await);
        assert_eq!(padded["code"], "invalid_arguments");
        // A tool that does not exist at all is a protocol error.
        assert!(
            crate::testing::call_tool(&server, "no_such_tool", serde_json::json!({}))
                .await
                .is_err()
        );
    }
    /// A principal with a call limit is told to slow down, not refused.
    #[tokio::test]
    async fn a_principal_call_limit_answers_rate_limited() {
        let mut limited = policy();
        limited.max_calls_per_minute = std::num::NonZeroU32::new(1);
        let (_dir, server) = authorized_as(Switches::default(), limited);
        let args = serde_json::json!({"symbol": "AAPL"});
        let _ = crate::testing::call_tool(&server, "get_quote", args.clone()).await;
        let second = crate::testing::call_tool(&server, "get_quote", args)
            .await
            .unwrap();
        assert_eq!(
            second.structured_content.unwrap()["error"]["code"],
            "rate_limited"
        );
    }

    /// An approved submission that fails before reaching the broker (here,
    /// for want of a Schwab session) keeps its approval for the retry.
    #[tokio::test]
    async fn an_unsent_submission_gives_its_approval_back() {
        let (_dir, server) = authorized_as(
            Switches {
                trading: true,
                cancel: false,
            },
            policy(),
        );
        let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
        let digest = intent_digest("place_order", &args);
        server
            .audit
            .approve(
                "desk",
                &digest,
                "operator",
                chrono::Utc::now().timestamp() + 60,
            )
            .await
            .unwrap();
        for _ in 0..2 {
            let failed = crate::testing::call_tool(&server, "place_order", args.clone())
                .await
                .unwrap();
            assert_eq!(
                failed.structured_content.unwrap()["error"]["code"],
                "unavailable"
            );
            assert!(server.audit.is_approved("desk", &digest).await.unwrap());
        }
        assert_eq!(server.audit.records().await.unwrap().len(), 2);
    }

    /// A dispatch whose process died after the audit record but before the
    /// venue journaled anything is settled from the venue's journal on the
    /// next submission, its approval given back, instead of blocking the
    /// principal until an operator steps in.
    #[tokio::test]
    async fn a_stranded_dispatch_is_settled_from_the_venue_journal() {
        let (_dir, server) = authorized_as(
            Switches {
                trading: true,
                cancel: false,
            },
            policy(),
        );
        let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
        let digest = intent_digest("place_order", &args);
        server
            .audit
            .approve(
                "desk",
                &digest,
                "operator",
                chrono::Utc::now().timestamp() + 600,
            )
            .await
            .unwrap();
        let stranded = server
            .audit
            .begin_once(
                "desk",
                "place_order",
                serde_json::json!({
                    "principal": "desk",
                    "intentDigest": digest,
                    "requestId": "lost",
                    "arguments": tag_intent(args.clone(), &digest),
                }),
                Some(digest.clone()),
            )
            .await
            .unwrap();
        // Too recent to judge: its dispatcher may still be running, and it
        // holds the one-use approval.
        let blocked = crate::testing::call_tool(&server, "place_order", args.clone())
            .await
            .unwrap();
        assert_eq!(
            blocked.structured_content.unwrap()["error"]["code"],
            "approval_required"
        );
        let id = stranded.clone();
        server
            .audit
            .database()
            .run(move |c| {
                c.execute(
                    "UPDATE submissions SET created_at=created_at-180000 WHERE id=?1",
                    [id],
                )
                .map_err(|e| rustyschwab::Error::Storage(e.to_string()))
            })
            .await
            .unwrap();
        let retried = crate::testing::call_tool(&server, "place_order", args.clone())
            .await
            .unwrap();
        // The retry itself reached the tool (and failed there, for want of
        // a Schwab session), so the stranded record no longer blocks it.
        assert_eq!(
            retried.structured_content.unwrap()["error"]["code"],
            "unavailable"
        );
        let settled = server.audit.record(&stranded).await.unwrap().unwrap();
        assert!(matches!(
            settled.outcome,
            Some(rustyschwab::execution::SubmissionOutcome::Reconciled { ref evidence })
                if evidence.contains("nothing reached the venue")
        ));
        assert!(server.audit.is_approved("desk", &digest).await.unwrap());
    }

    /// The digest and approval bind the model's arguments; only the
    /// dispatched copy carries the derived tag, and an explicit tag stays.
    #[tokio::test]
    async fn submissions_are_tagged_with_their_intent_digest() {
        let (_dir, mut server) = authorized();
        let mut policy = policy();
        policy.require_approval = false;
        server.principal = Arc::new(policy);
        let args = serde_json::json!({"account_hash":"A","order":{"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"50","orderLegCollection":[{"quantity":"2","instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]}});
        let digest = intent_digest("place_order", &args);
        assert!(
            crate::testing::call_tool(&server, "place_order", args.clone())
                .await
                .unwrap()
                .is_error
        );
        let mut explicit = args.clone();
        explicit["order"]["tag"] = "desk-7".into();
        assert!(
            crate::testing::call_tool(&server, "place_order", explicit.clone())
                .await
                .unwrap()
                .is_error
        );
        let records = server.audit.records().await.unwrap();
        assert_eq!(records.len(), 2);
        let derived = format!("{INTENT_TAG_PREFIX}{}", &digest[..32]);
        let audited = |tag: &str| {
            &records
                .iter()
                .find(|r| r.request["arguments"]["order"]["tag"] == tag)
                .unwrap_or_else(|| panic!("no audit record tagged {tag}"))
                .request
        };
        assert_eq!(audited(&derived)["intentDigest"], digest);
        assert_eq!(
            audited("desk-7")["intentDigest"],
            intent_digest("place_order", &explicit)
        );
        assert_ne!(audited("desk-7")["intentDigest"], digest);

        let mut null_tag = args.clone();
        null_tag["order"]["tag"] = Value::Null;
        assert_eq!(tag_intent(null_tag, &digest)["order"]["tag"], derived);
        let not_an_order = serde_json::json!({"account_hash":"A","order":"?"});
        assert_eq!(tag_intent(not_an_order.clone(), &digest), not_an_order);
    }
    /// Prompts and resources follow the principal's tools and accounts: a
    /// principal with `check_order` is offered both, rendered for the tools
    /// and switches it has; one without sees neither, and the capabilities
    /// its stdio dispatcher advertises agree.
    #[tokio::test]
    async fn guidance_is_gated_by_the_principal() {
        use crate::testing::{prompt_text, prompts, read_text, resources};
        let uri = guidance::ORDER_SPEC_URI;
        let prompt = guidance::PROPOSE_TRADE;
        let args = |account: &str| Some(serde_json::json!({"account_hash": account}));

        let (_dir, desk) = authorized();
        assert_eq!(resources(&desk).await.len(), 1);
        assert_eq!(prompts(&desk).await.len(), 1);
        assert!(desk.offers_guidance());
        assert!(
            read_text(&desk, uri)
                .await
                .unwrap()
                .starts_with("# OrderSpec")
        );
        assert!(read_text(&desk, "schwab://other").await.is_err());
        // Held `place_order`, but the trading switch is off.
        let text = prompt_text(&desk, prompt, args("A")).await.unwrap();
        assert!(text.contains("Call `get_account`"), "{text}");
        assert!(!text.contains("`get_quotes`"), "{text}");
        assert!(
            text.contains("does not submit orders (the operator's trading switch is off)"),
            "{text}"
        );
        // Another account, or a missing one, is refused before rendering.
        let denied = prompt_text(&desk, prompt, args("B")).await.unwrap_err();
        assert!(
            denied.to_string().contains("Account not authorized"),
            "{denied}"
        );
        assert!(prompt_text(&desk, prompt, None).await.is_err());
        assert!(prompt_text(&desk, "other", args("A")).await.is_err());

        // With the switch on, the same principal is walked through placing it.
        let (_dir, trading) = authorized_as(
            Switches {
                trading: true,
                cancel: true,
            },
            policy(),
        );
        let text = prompt_text(&trading, prompt, args("A")).await.unwrap();
        assert!(text.contains("call `place_order`"), "{text}");
        assert!(!text.contains("does not submit"), "{text}");

        // A reader holds no order tool: nothing is listed or served.
        let mut reader = policy();
        reader.tools = ["get_account", "get_quotes"].map(String::from).into();
        let (_dir, reader) = authorized_as(Switches::default(), reader);
        assert!(resources(&reader).await.is_empty());
        assert!(prompts(&reader).await.is_empty());
        assert!(!reader.offers_guidance());
        assert!(read_text(&reader, uri).await.is_err());
        assert!(prompt_text(&reader, prompt, args("A")).await.is_err());
    }

    /// Through the dispatcher a client talks to, a tool that exists but is
    /// not granted is refused as `not_permitted` in the contract's shape,
    /// and only the granted tools are listed.
    #[tokio::test]
    async fn ungranted_tools_are_refused_on_the_wire() {
        use tower::{Service, ServiceExt};
        let (_dir, server) = authorized();
        let mut dispatcher = server.dispatcher();
        let meta = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let mut send = async |method: &str, params: Value| {
            let request = turbomcp::JsonRpcRequest::new(1, method, Some(params));
            let reply = dispatcher
                .ready()
                .await
                .unwrap()
                .call(request.into())
                .await
                .unwrap()
                .unwrap();
            let turbomcp::JsonRpcMessage::Response(reply) = reply else {
                panic!("expected a response");
            };
            reply.result.unwrap()
        };
        let refused = send(
            "tools/call",
            serde_json::json!({"name": "get_quotes", "arguments": {"symbols": ["AAPL"]},
                "_meta": meta}),
        )
        .await;
        assert_eq!(refused["isError"], true, "{refused}");
        assert_eq!(
            refused["structuredContent"]["error"]["code"], "not_permitted",
            "{refused}"
        );
        let listed = send("tools/list", serde_json::json!({"_meta": meta})).await;
        let names: Vec<&str> = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"get_account") && !names.contains(&"get_quotes"),
            "{names:?}"
        );

        // A tool the server does not have is a protocol error: invalid
        // params, as every revision lists an unknown tool.
        let unknown = serde_json::json!({"name": "no_such_tool", "arguments": {}, "_meta": meta});
        let request = turbomcp::JsonRpcRequest::new(2, "tools/call", Some(unknown));
        let reply = dispatcher
            .ready()
            .await
            .unwrap()
            .call(request.into())
            .await
            .unwrap();
        let Some(turbomcp::JsonRpcMessage::Response(reply)) = reply else {
            panic!("expected a response");
        };
        assert_eq!(reply.error.map(|e| e.code), Some(-32602));
    }
}
