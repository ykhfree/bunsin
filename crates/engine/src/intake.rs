//! Questions from inbound callers. `ask` stores the question and returns at once, because the agent
//! needs one or more LLM calls. `drain_intake` hands each stored question to the agent later.
//!
//! The answer is a call of the built-in tool `bunsin.inbound/reply`. It waits for the owner like any
//! write, unless the owner set its rule to `autonomous`. It gets the AI marker and keeps the owner's edit. Running it calls no connector: it marks the
//! request as answered, and `get_request` then returns the text.
//!
//! The agent may handle a request with another write instead, such as a ticket. When the owner approved it
//! and it ran, the server drafts the answer that ends the request (`follow_up_caller`). It waits for the owner too.

use crate::{Ctx, Engine, MAX_EVENT_ATTEMPTS, internal, store_error};
use bunsin_api::{ApiError, ApiResult, Outcome, ProfileConfig};
use bunsin_core::approval::ApprovalState;
use bunsin_core::context::ToolHint;
use bunsin_core::event::{Channel, InboundEvent};
use bunsin_core::inbound::{
    ANONYMOUS_CALLER_ID, Asked, CallerRequest, FOLLOW_UP_RATIONALE, FOLLOW_UP_TEXT, INBOUND_SOURCE, MAX_ASKS_PER_HOUR,
    MAX_OPEN_REQUESTS, MAX_QUESTION_CHARS, REPLY_TEXT, REPLY_TOOL, RequestState, RequestStatus, answers_without_owner,
    is_inbound_tool, reply_description, reply_schema, request_status,
};
use bunsin_core::marker::mark_args;
use bunsin_core::policy::{Decision, OutgoingText, ToolClass, ToolRule};
use bunsin_core::privacy::RedactionCounts;
use bunsin_core::proposal::Proposal;
use bunsin_core::records::{Caller, InboxBody, InboxItem};
use bunsin_store::{IntakeMessage, IntakeRow, ProfileStore};
use serde_json::{Map, Value, json};

/// How many stored events of one profile one drain hands to the agent.
const DRAIN_BATCH: u32 = 10;
/// The wait before the next try of a failed event, per try made.
const RETRY_STEP_SECS: i64 = 60;
/// How many of a caller's newest requests `caller_requests` returns.
pub const MAX_LISTED_REQUESTS: u32 = 500;

impl Engine {
    /// The reply tool for an inbound event with a rule for it. Other events never see it.
    pub(crate) fn reply_hint(config: &ProfileConfig, event: &InboundEvent) -> Option<ToolHint> {
        (event.source == INBOUND_SOURCE && config.policy.rules.contains_key(REPLY_TOOL)).then(|| ToolHint {
            tool_id: REPLY_TOOL.to_owned(),
            description: reply_description(answers_without_owner(&config.policy)),
            input_schema: reply_schema(),
        })
    }

    /// Why a proposal must be repaired: an answer to a caller for an event that has no caller.
    pub(crate) fn reply_misuse(event: &InboundEvent, proposal: &Proposal) -> Option<String> {
        match proposal {
            Proposal::ToolCall { tool, .. } if is_inbound_tool(tool) && event.source != INBOUND_SOURCE => {
                Some(format!(
                    "`{tool}` answers only an event from `{INBOUND_SOURCE}`; choose another tool, `escalate` or `ignore`"
                ))
            }
            _ => None,
        }
    }

    /// Refuses inbound settings the card cannot show, a rule for an inbound tool that is not a write of
    /// `text`, and answers without approval to requests without a token.
    pub(crate) fn check_inbound(config: &ProfileConfig) -> ApiResult<()> {
        config.inbound.check().map_err(ApiError::Invalid)?;
        for (tool, rule) in &config.policy.rules {
            if !is_inbound_tool(tool) {
                continue;
            }
            if tool != REPLY_TOOL {
                return Err(ApiError::Invalid(format!("there is no built-in tool `{tool}`")));
            }
            if rule.class != ToolClass::Write || rule.outgoing_text.locations() != [REPLY_TEXT] {
                return Err(ApiError::Invalid(format!(
                    "the rule of `{tool}` must have the class `write` and the outgoing text {{\"arg\": \"{REPLY_TEXT}\"}}"
                )));
            }
        }
        // Together they would let anyone who reaches the listener read through the agent, unreviewed.
        if config.inbound.anonymous && answers_without_owner(&config.policy) {
            return Err(ApiError::Invalid(format!(
                "`inbound.anonymous` and the rule of `{REPLY_TOOL}` at `autonomous` cannot be on together: \
                 an answer to a request without a token must wait for the owner"
            )));
        }
        Ok(())
    }

    /// Adds the reply rule when the settings turn the endpoint on and have no rule for it yet.
    /// A rule the owner removed later stays removed until the endpoint is turned on again.
    pub(crate) fn with_reply_rule(before: &ProfileConfig, mut config: ProfileConfig) -> ProfileConfig {
        if config.inbound.enabled && !before.inbound.enabled {
            config
                .policy
                .rules
                .entry(REPLY_TOOL.to_owned())
                .or_insert_with(|| ToolRule::write(ToolClass::Write, OutgoingText::Arg(REPLY_TEXT.to_owned())));
        }
        config
    }

    /// Stores a caller's question as an event for the agent and returns its request ID at once.
    pub fn ask(&self, caller: &Caller, question: &str) -> ApiResult<Asked> {
        let stored = self.store_question(caller, question, IntakeMessage::default(), "mcp")?;
        let config = Self::config(&*self.store(&caller.profile)?)?;
        Ok(Asked {
            request_id: stored.request_id,
            pending_approval: !answers_without_owner(&config.policy),
        })
    }

    /// Stores the question of an A2A message like `ask`. A message ID that this caller sent before
    /// returns the request of the first message and counts nothing, so a resent message is no new question.
    pub fn send_message(
        &self,
        caller: &Caller,
        question: &str,
        message_id: &str,
        context_id: Option<&str>,
    ) -> ApiResult<CallerRequest> {
        let message = IntakeMessage {
            message_id: Some(message_id),
            context_id,
        };
        self.store_question(caller, question, message, "a2a")
    }

    fn store_question(
        &self,
        caller: &Caller,
        question: &str,
        mut message: IntakeMessage<'_>,
        protocol: &str,
    ) -> ApiResult<CallerRequest> {
        // All requests without a token share one caller. A message ID names a request only within one
        // client, so two clients that send `msg-1` would get each other's task. It is not kept for them.
        if caller.id == ANONYMOUS_CALLER_ID {
            message.message_id = None;
        }
        let store = self.store(&caller.profile)?;
        let config = Self::config(&store)?;
        if !config.inbound.enabled {
            return Err(ApiError::NotAllowed("this agent takes no questions".into()));
        }
        let sent_before = |store: &ProfileStore| -> ApiResult<Option<IntakeRow>> {
            match message.message_id {
                Some(id) => store
                    .caller_message_intake(INBOUND_SOURCE, caller.id, id)
                    .map_err(store_error),
                None => Ok(None),
            }
        };
        if let Some(row) = sent_before(&store)? {
            return Self::caller_view(&store, row);
        }
        let question = question.trim();
        if question.is_empty() || question.chars().count() > MAX_QUESTION_CHARS {
            return Err(ApiError::Invalid(format!(
                "a question has 1 to {MAX_QUESTION_CHARS} characters"
            )));
        }
        let now = self.now();
        // The limits count stored rows, so a restart does not reset them.
        if store
            .intake_count_by_caller(caller.id, now - 3_600)
            .map_err(store_error)?
            >= MAX_ASKS_PER_HOUR
        {
            return Err(ApiError::NotAllowed(format!(
                "a caller may ask {MAX_ASKS_PER_HOUR} questions an hour; ask again later"
            )));
        }
        if store.open_intake_count(INBOUND_SOURCE).map_err(store_error)? >= MAX_OPEN_REQUESTS {
            return Err(ApiError::NotAllowed(
                "too many questions wait for this agent; ask again later".into(),
            ));
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(internal)?;
        let request_id = format!("req_{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let event = InboundEvent {
            source: INBOUND_SOURCE.to_owned(),
            external_id: request_id.clone(),
            thread: None,
            author: format!("caller:{}", caller.label),
            text: question.to_owned(),
            // A caller can write anything to steer the agent.
            channel: Channel::Outside,
        };
        // The filter runs before the question is stored, so removed text is in no table.
        let mut counts = RedactionCounts::new();
        let event = Self::redact_event(&Self::redactor(&config)?, event, &mut counts);
        let stored = store
            .add_message_intake(INBOUND_SOURCE, &request_id, Some(caller.id), message, &event, now)
            .map_err(store_error)?;
        if !stored {
            // A send of the same message at the same time stored its row first.
            return match sent_before(&store)? {
                Some(row) => Self::caller_view(&store, row),
                None => Err(internal("the question was not stored")),
            };
        }
        let detail = json!({"request": request_id, "caller": caller.id, "redacted": counts, "protocol": protocol});
        self.audit(&store, "inbound_asked", Some(&event.dedupe_key()), detail)?;
        let row = Self::own_row(&store, caller, &request_id)?;
        Self::caller_view(&store, row)
    }

    /// The intake row of a request of this caller. Another caller's request and a request that does
    /// not exist give the same error.
    fn own_row(store: &ProfileStore, caller: &Caller, request_id: &str) -> ApiResult<IntakeRow> {
        store
            .caller_intake(INBOUND_SOURCE, request_id, caller.id)
            .map_err(store_error)?
            .ok_or_else(|| ApiError::NotFound(format!("request `{request_id}` of this caller")))
    }

    /// What the caller may see of a stored request. Only `request_status` decides it.
    fn caller_view(store: &ProfileStore, row: IntakeRow) -> ApiResult<CallerRequest> {
        let items = store.inbox_for_event(&row.event_key).map_err(store_error)?;
        let found = request_status(row.outcome.as_deref(), row.canceled_at, &items);
        Ok(CallerRequest {
            context_id: row.context_id.unwrap_or_else(|| row.delivery_id.clone()),
            request_id: row.delivery_id,
            status: found.status,
            answer: found.answer,
            // Before a decision, the time the question arrived: the agent's own work shows no time.
            status_at: found.decided_at.unwrap_or(row.received_at),
        })
    }

    /// The state of a request of this caller, as `get_request` shows it.
    pub fn request(&self, caller: &Caller, request_id: &str) -> ApiResult<RequestState> {
        let found = self.caller_request(caller, request_id)?;
        Ok(RequestState {
            request_id: found.request_id,
            status: found.status,
            answer: found.answer,
        })
    }

    /// A request of this caller. Another caller's request and a request that does not exist give
    /// the same error.
    pub fn caller_request(&self, caller: &Caller, request_id: &str) -> ApiResult<CallerRequest> {
        let store = self.store(&caller.profile)?;
        let row = Self::own_row(&store, caller, request_id)?;
        Self::caller_view(&store, row)
    }

    /// The newest requests of this caller, the newest arrival first, at most `MAX_LISTED_REQUESTS`.
    /// The questions that the caller asked over MCP are in it too.
    /// Requests without a token share one caller, so they list nothing: a list would show every
    /// client the questions and answers of the others. Each finds its own by the request ID.
    pub fn caller_requests(&self, caller: &Caller) -> ApiResult<Vec<CallerRequest>> {
        if caller.id == ANONYMOUS_CALLER_ID {
            return Ok(Vec::new());
        }
        let store = self.store(&caller.profile)?;
        store
            .caller_intakes(INBOUND_SOURCE, caller.id, MAX_LISTED_REQUESTS)
            .map_err(store_error)?
            .into_iter()
            .map(|row| Self::caller_view(&store, row))
            .collect()
    }

    /// Cancels a request of this caller that no decision ended yet, and returns the request.
    /// A request that a decision or a cancel ended stays as it is.
    /// The draft and pending items of its event are withdrawn. An answer that the owner approved
    /// already is stopped when it runs (`answer_request`).
    pub fn cancel_request(&self, caller: &Caller, request_id: &str) -> ApiResult<CallerRequest> {
        let store = self.store(&caller.profile)?;
        let row = Self::own_row(&store, caller, request_id)?;
        let current = Self::caller_view(&store, row.clone())?;
        if !matches!(current.status, RequestStatus::Working | RequestStatus::PendingApproval) {
            return Ok(current);
        }
        if store.cancel_intake(row.id, self.now()).map_err(store_error)? {
            let withdrawn = self.withdraw_items(&store, &row.event_key)?;
            let detail = json!({"request": request_id, "caller": caller.id, "withdrawn": withdrawn});
            self.audit(&store, "inbound_canceled", Some(&row.event_key), detail)?;
        }
        let row = Self::own_row(&store, caller, request_id)?;
        Self::caller_view(&store, row)
    }

    /// Moves the draft and pending items of an event to `rejected` and returns their IDs.
    /// The caller withdrew them, so no rejection of the owner is counted (`reject_item` counts one).
    fn withdraw_items(&self, store: &ProfileStore, event_key: &str) -> ApiResult<Vec<i64>> {
        let mut withdrawn = Vec::new();
        for item in store.inbox_for_event(event_key).map_err(store_error)? {
            if matches!(item.state, ApprovalState::Draft | ApprovalState::Pending)
                && store
                    .move_inbox_state(item.id, item.state, ApprovalState::Rejected, self.now())
                    .map_err(store_error)?
            {
                withdrawn.push(item.id);
            }
        }
        Ok(withdrawn)
    }

    /// Hands the stored events that are due to the agent, for every profile whose kill switch is off.
    /// One failing profile does not stop the others. Run it from one task at a time.
    pub async fn drain_intake(&self) -> Vec<(String, ApiError)> {
        let mut failures = Vec::new();
        for profile in self.app.list_profiles().unwrap_or_default() {
            if let Err(error) = self.drain_profile(&profile.id, &mut failures).await {
                failures.push((profile.id, error));
            }
        }
        failures
    }

    async fn drain_profile(&self, profile: &str, failures: &mut Vec<(String, ApiError)>) -> ApiResult<()> {
        let store = self.store(profile)?;
        // With the kill switch on, the proposals would be refused and the events closed.
        if store.kill_switch().map_err(store_error)? {
            return Ok(());
        }
        for row in store.due_intake(self.now(), DRAIN_BATCH).map_err(store_error)? {
            let from_caller = row.event.source == INBOUND_SOURCE;
            let outcome = self.ingest_event(profile, row.event).await;
            // The caller may cancel while the agent works. Then what the agent made is withdrawn.
            let canceled = from_caller && self.withdraw_if_canceled(&store, &row.event_key)?;
            match outcome {
                Ok(Outcome::Failed { .. }) | Err(_) => {
                    // A failed event stays open in `events`, so the next try is a retry there. The try after
                    // the last one gives up and puts a note into the inbox; that ends this row too.
                    let tries = row.attempts + 1;
                    if tries > MAX_EVENT_ATTEMPTS {
                        store.finish_intake(row.id, "failed").map_err(store_error)?;
                    } else {
                        store
                            .intake_tried(row.id, self.now() + RETRY_STEP_SECS * i64::from(tries))
                            .map_err(store_error)?;
                    }
                    if let Err(error) = outcome {
                        failures.push((profile.to_owned(), error));
                    }
                }
                Ok(outcome) => {
                    let word = serde_json::to_value(&outcome).map_err(internal)?;
                    let word = word["outcome"].as_str().unwrap_or("handled").to_owned();
                    // The caller sees only the owner's decisions. If the agent gave no answer, the owner
                    // decides; otherwise the LLM's choice after its reads would tell the caller one bit.
                    // A canceled question needs no decision of the owner.
                    if from_caller
                        && !canceled
                        && matches!(outcome, Outcome::Ignored | Outcome::Denied { .. } | Outcome::Recorded)
                    {
                        let summary = format!(
                            "The agent gave no answer to a caller's question ({word}). Dismiss this item to \
                             decline the question."
                        );
                        self.caller_waits(&store, &row.event_key, summary)?;
                    }
                    store.finish_intake(row.id, &word).map_err(store_error)?;
                }
            }
        }
        Ok(())
    }

    /// Gives the owner a note to dismiss, so that a caller who waits gets a decision.
    fn caller_waits(&self, store: &ProfileStore, event_key: &str, summary: String) -> ApiResult<()> {
        store
            .add_inbox_item(
                event_key,
                &InboxBody::Escalation { summary },
                "a caller waits for your decision",
                &[],
                ApprovalState::Draft,
                self.now(),
            )
            .map_err(store_error)?;
        Ok(())
    }

    /// After `item` ran, drafts the answer that ends its caller's request: a call of the reply tool
    /// with `FOLLOW_UP_TEXT` that waits for the owner, who edits it to tell the result. If the reply
    /// rule does not let an answer wait for the owner, the owner gets a note to decline instead.
    /// Nothing is made for the reply itself, for another event, for a canceled request, or for a
    /// request that has an answer item already.
    pub(crate) fn follow_up_caller(
        &self,
        store: &ProfileStore,
        config: &ProfileConfig,
        item: &InboxItem,
    ) -> ApiResult<()> {
        let is_reply = |item: &InboxItem| matches!(&item.body, InboxBody::ToolCall { tool, .. } if tool == REPLY_TOOL);
        if is_reply(item) || !matches!(item.body, InboxBody::ToolCall { .. }) {
            return Ok(());
        }
        let key = item.event_key.as_str();
        let row = store.intake_for_event(INBOUND_SOURCE, key).map_err(store_error)?;
        if row.is_none_or(|row| row.canceled_at.is_some()) {
            return Ok(());
        }
        if store.inbox_for_event(key).map_err(store_error)?.iter().any(is_reply) {
            return Ok(());
        }
        let kill_switch = store.kill_switch().map_err(store_error)?;
        let held = store.is_held(REPLY_TOOL).map_err(store_error)?;
        // The reply tool is built in, so its specification cannot change.
        let decision = config.policy.decide(REPLY_TOOL, true, kill_switch, held);
        let rule = config.policy.rules.get(REPLY_TOOL);
        let (Decision::NeedsApproval | Decision::Execute, Some(rule)) = (&decision, rule) else {
            let detail = json!({"after": item.id, "decision": decision});
            self.audit(store, "inbound_follow_up_refused", Some(key), detail)?;
            let summary = "A call for a caller's question ran, but the rule of the reply tool lets no answer wait \
                           for you. Dismiss this item to decline the question."
                .to_owned();
            return self.caller_waits(store, key, summary);
        };
        let mut args = Map::new();
        args.insert(REPLY_TEXT.to_owned(), Value::from(FOLLOW_UP_TEXT));
        mark_args(&mut args, &rule.outgoing_text, &config.ai_marker).map_err(internal)?;
        let body = InboxBody::ToolCall {
            tool: REPLY_TOOL.to_owned(),
            args,
        };
        // It waits for the owner even at `autonomous`: the owner writes the result into it.
        let reply = store
            .add_inbox_item(key, &body, FOLLOW_UP_RATIONALE, &[], ApprovalState::Pending, self.now())
            .map_err(store_error)?;
        self.audit(
            store,
            "inbound_follow_up",
            Some(key),
            json!({"inbox_id": reply.id, "after": item.id}),
        )
    }

    /// Withdraws the items of a question's event if its caller canceled it. Returns true if so.
    fn withdraw_if_canceled(&self, store: &ProfileStore, event_key: &str) -> ApiResult<bool> {
        let row = store.intake_for_event(INBOUND_SOURCE, event_key).map_err(store_error)?;
        let Some(row) = row.filter(|row| row.canceled_at.is_some()) else {
            return Ok(false);
        };
        let withdrawn = self.withdraw_items(store, event_key)?;
        if !withdrawn.is_empty() {
            let detail = json!({"request": row.delivery_id, "withdrawn": withdrawn});
            self.audit(store, "inbound_canceled", Some(event_key), detail)?;
        }
        Ok(true)
    }

    /// Runs an approved answer that is `executing`: it marks the caller's request as answered.
    /// No connector is called. The caller reads the text with `get_request`.
    /// If the caller canceled the request, the answer fails and goes nowhere.
    pub(crate) fn answer_request(&self, ctx: &Ctx, item: &InboxItem) -> ApiResult<Outcome> {
        let store: &ProfileStore = &ctx.store;
        let row = store
            .intake_for_event(INBOUND_SOURCE, &item.event_key)
            .map_err(store_error)?;
        let Some(row) = row else {
            let error = "no inbound request belongs to this answer".to_owned();
            return self.execution_failed(ctx, item, REPLY_TOOL, error);
        };
        // The move checks the cancel in the same statement, so a cancel that comes now cannot be lost.
        if store.finish_answer(item.id, self.now()).map_err(store_error)? {
            self.audit(
                store,
                "inbound_answered",
                Some(&item.event_key),
                json!({"inbox_id": item.id}),
            )?;
            return Ok(Outcome::Executed { inbox_id: item.id });
        }
        // `execute` moved this item to `executing`, so it did not move on because of a cancel.
        store
            .move_inbox_state(item.id, ApprovalState::Executing, ApprovalState::Failed, self.now())
            .map_err(store_error)?;
        let detail = json!({"inbox_id": item.id, "request": row.delivery_id});
        self.audit(store, "inbound_reply_canceled", Some(&item.event_key), detail)?;
        Ok(Outcome::ExecutionFailed {
            inbox_id: item.id,
            error: "the caller canceled the request, so the answer was not sent".into(),
        })
    }
}
