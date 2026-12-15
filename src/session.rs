use crate::{api::Client, runtime::Hub, skills, tool_calls};
use anyhow::{Context, Result};
use boid::Tools;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
mod compaction;
mod context;
mod history;
mod parallel;
mod prompt;
pub(crate) use context::ContextEdit;
use history::ModelHistory;

// Provider events whose information is not already reconstructable from the
// model history or displayed stream deltas. Do not copy HTTP headers, tokens,
// or a completed response's entire output window a second time.
fn trace_provider_event(event: &Value) -> Option<Value> {
    let kind = event["type"].as_str()?;
    match kind {
        "boid.request_start" | "boid.request_retry"
        | "boid.provider_response_headers" => Some(event.clone()),
        "boid.request_failure" => {
            let failure = &event["failure"];
            Some(json!({"type":kind,"failure":{
                "observed_at_ms":failure.get("observed_at_ms"),
                "billing_route":failure.get("billing_route"),
                "model":failure.get("model"),
                "http_attempt":failure.get("http_attempt"),
                "phase":failure.get("phase"),
                "http_status":failure.get("http_status"),
                "request_id":failure.get("request_id"),
                "error_code":failure.get("error_code"),
                "retry_after_ms":failure.get("retry_after_ms"),
                "retry_delay_ms":failure.get("retry_delay_ms"),
                "output_started":failure.get("output_started"),
            }}))
        },
        "response.output_item.done" => Some(json!({
            "type":kind,"output_index":event.get("output_index"),
            "item":{"id":event.pointer("/item/id"),
                "type":event.pointer("/item/type"),
                "call_id":event.pointer("/item/call_id")},
            "content_source":"validated_model_history_if_completed"
        })),
        "response.created" | "response.in_progress" | "response.queued"
        | "response.completed" | "response.failed" | "response.incomplete" => {
            let response = &event["response"];
            Some(json!({"type":kind,"response":{
                "id":response.get("id"),"model":response.get("model"),
                "status":response.get("status"),"usage":response.get("usage"),
                "service_tier":response.get("service_tier"),
                "incomplete_details":response.get("incomplete_details"),
            }}))
        }
        "error" => Some(json!({"type":kind,
            "error_code":event.pointer("/error/code"),
            "error_type":event.pointer("/error/type")})),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl ContextUsage {
    fn from_event(event: &Value) -> Option<Self> {
        let usage = &event["response"]["usage"];
        Some(Self {
            input_tokens: usage["input_tokens"].as_u64()?,
            output_tokens: usage["output_tokens"].as_u64()?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SubagentScope {
    pub parent_id: String,
    pub target_id: String,
    pub template: String,
    pub call_id: String,
    pub authorization_entry: String,
    pub arguments_digest: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
    pub model: String,
    pub instructions: String,
    pub tools: Value,
    #[serde(default, skip_serializing)]
    pub skills: skills::Skills,
    #[serde(default)]
    pub skill_snapshot: Option<String>,
    #[serde(default)]
    pub skill_base: Option<String>,
    #[serde(default)]
    pub skill_warnings: Vec<String>,
    #[serde(default)]
    pub profile: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subagent: Option<SubagentScope>,
    request_in_flight: bool,
    // Optimization only: immutable-item identity validates the prior boundary.
    // Restart begins a fresh cursor; it never rewrites persisted history.
    #[serde(skip)]
    cache_boundary: Option<crate::request_context::cache::Boundary>,
    history: ModelHistory,
    pending: VecDeque<Call>,
    running: Option<Call>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parallel_running: Vec<Call>,
    pub partial_text: String,
    #[serde(default)]
    model_requests: u64,
    #[serde(default)]
    compact_requested: bool,
    #[serde(default)]
    compact_resume: bool,
    #[serde(default)]
    compact_in_flight: bool,
    #[serde(default)]
    auto_oai_compact: bool,
    #[serde(default)]
    auto_oai_compact_mini: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_compact_preference_set: Option<bool>,
    #[serde(default)]
    compact_automatic: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_trace_keeps_completed_items_and_drops_failure_messages() {
        let failure = json!({"type":"boid.request_failure","failure":{
            "http_attempt":1,"http_status":429,"error_code":"rate_limit",
            "retry_delay_ms":1000,"message":"secret-bearing provider text"}});
        let captured = trace_provider_event(&failure).unwrap();
        assert_eq!(captured["failure"]["error_code"], "rate_limit");
        assert!(captured["failure"].get("message").is_none());
        let item = json!({"type":"reasoning","id":"rs-fixture",
            "encrypted_content":"opaque"});
        let captured = trace_provider_event(&json!({"type":"response.output_item.done",
            "output_index":0,"item":item})).unwrap();
        assert_eq!(captured["item"]["id"], "rs-fixture");
        assert_eq!(captured["content_source"], "validated_model_history_if_completed");
        assert!(captured["item"].get("encrypted_content").is_none());
        assert!(trace_provider_event(&json!({"type":"response.output_text.delta",
            "delta":"already recorded in the visible transcript"})).is_none());
    }

    #[test]
    fn checkpoint_histories_share_payloads_and_preserve_storage() {
        let original = json!([
            {"role":"user","content":[{"type":"input_text","text":"retained input"}]},
            {"type":"reasoning","encrypted_content":"opaque retained bytes"},
            {"type":"function_call","call_id":"call-1","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}"},
            {"type":"function_call_output","call_id":"call-1","output":"retained result"}
        ]);
        let mut history: ModelHistory = serde_json::from_value(original.clone()).unwrap();
        let checkpoint = history.clone();
        assert!(Arc::ptr_eq(&history[0], &checkpoint[0]));
        assert_eq!(
            serde_json::to_vec(&checkpoint).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
        history.push(json!({"role":"user","content":"new input"}));
        assert_eq!(checkpoint.len(), 4);
        assert!(Arc::ptr_eq(&history[3], &checkpoint[3]));
        history.clear();
        assert_eq!(serde_json::to_value(&checkpoint).unwrap(), original);
        let restored: ModelHistory =
            serde_json::from_slice(&serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), original);
    }

    #[tokio::test]
    async fn interruption_accounts_for_running_and_unstarted_calls() {
        let hub = Hub::new(Client::test_client()).unwrap();
        let call = |id: &str| Call {
            id: id.into(),
            name: "exec_command".into(),
            arguments: "{}".into(),
            argument_entry: None,
        };
        let mut session = Session::default();
        session
            .history
            .push(json!({"type":"reasoning","encrypted_content":"opaque"}));
        session.running = Some(call("running"));
        session.pending.push_back(call("unstarted"));
        session.interrupt(&hub, "test");
        session.user("Keep the earlier result, change direction.".into());
        assert_eq!(session.history[0]["encrypted_content"], "opaque");
        assert_eq!(session.history[1]["call_id"], "running");
        assert!(
            session.history[1]["output"]
                .as_str()
                .unwrap()
                .contains("partially completed")
        );
        assert_eq!(session.history[2]["call_id"], "unstarted");
        assert!(
            session.history[2]["output"]
                .as_str()
                .unwrap()
                .contains("Not executed")
        );
        assert_eq!(session.history[3]["role"], "user");
        assert!(session.running.is_none() && session.pending.is_empty());
    }

    #[test]
    fn restored_sessions_receive_current_wake_definition_once() {
        let retained = json!({"type":"function", "name":"fixture_tool", "description":"keep me"});
        let mut session = Session {
            tools: json!([{"type":"function", "name":"read_peer_trace", "description":"old"}, {"type":"function", "name":"set_working_context"}, retained.clone()]),
            ..Session::default()
        };
        session.ensure_peer_trace_tool();
        session.ensure_peer_trace_tool();
        let tools = session.tools.as_array().unwrap();
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool["name"] == "wake_agent")
                .count(),
            1
        );
        assert_eq!(
            tools
                .iter()
                .find(|tool| tool["name"] == "wake_agent")
                .unwrap(),
            &tool_calls::wake_agent_definition()
        );
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool["name"] == "read_peer_trace")
                .count(),
            1
        );
        assert!(
            !tools
                .iter()
                .any(|tool| tool["name"] == "set_working_context")
        );
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool["name"] == "set_role_context")
                .count(),
            1
        );
        assert!(tools.contains(&retained));
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool["name"] == "clear_peer_context_first_half")
                .count(),
            1
        );
        let initial = tool_calls::definitions();
        assert_eq!(
            initial
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["name"] == "wake_agent")
                .count(),
            1
        );
    }

    #[test]
    fn interrupted_wake_recovers_its_existing_receipt_without_replaying() {
        let mut session = Session::default();
        session.running = Some(Call {
            id: "wake-call".into(),
            name: "wake_agent".into(),
            arguments: json!({"to":"recipient", "text":"Continue the assigned work"}).to_string(),
            argument_entry: None,
        });
        assert_eq!(session.recovering_send_call(), Some("wake-call"));
        assert!(session.recover_sends("sender", &BTreeMap::new()).is_empty());
        assert!(
            session.running.is_some(),
            "missing receipt must not fabricate success"
        );
        let message: crate::runtime::Communication = serde_json::from_value(json!({
            "id":"message-id", "sender_id":"sender", "recipient_id":"recipient",
            "sender_name":"canary", "recipient_name":"swift", "call_id":"wake-call",
            "sender_entry":"entry-id", "text":"Continue the assigned work", "urgency":"regular",
            "state":"queued", "applied_batch":null, "blocked":false, "persisted":true, "wake":true
        }))
        .unwrap();
        let receipt = message.receipt();
        assert_eq!(receipt["wake_requested"], true);
        let mut plain_send = serde_json::to_value(&message).unwrap();
        plain_send["wake"] = json!(false);
        let wrong_kind = BTreeMap::from([(
            ("sender".into(), "wake-call".into()),
            serde_json::from_value(plain_send).unwrap(),
        )]);
        assert!(session.recover_sends("sender", &wrong_kind).is_empty());
        assert!(
            session.running.is_some(),
            "a send receipt must not satisfy a wake call"
        );
        let messages = BTreeMap::from([(("sender".into(), "wake-call".into()), message)]);
        let entries = session.recover_sends("sender", &messages);
        assert!(session.running.is_none());
        assert_eq!(entries.len(), 1);
        assert!(entries[0].1.starts_with("wake_agent (wake-call)\n"));
        assert_eq!(session.history.len(), 1);
        assert_eq!(session.history[0]["call_id"], "wake-call");
        assert_eq!(
            serde_json::from_str::<Value>(session.history[0]["output"].as_str().unwrap()).unwrap(),
            receipt
        );
        assert!(session.recover_sends("sender", &messages).is_empty());
        assert!(session.recover().is_empty());
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Call {
    id: String,
    name: String,
    arguments: String,
    argument_entry: Option<String>,
}
impl Session {
    pub fn new(model: String, instructions: String, tools: Value, identity: String) -> Self {
        let mut session = Self {
            model,
            instructions,
            tools,
            ..Self::default()
        };
        session.auto_oai_compact_mini = true;
        session.auto_compact_preference_set = Some(false);
        session.user(identity);
        session
    }
    pub fn ensure_peer_trace_tool(&mut self) {
        if self.subagent.is_some() {
            return;
        }
        if let Some(tools) = self.tools.as_array_mut() {
            // Saved calls retain the legacy name; new requests advertise only the current tool.
            tools.retain(|tool| tool["name"] != "set_working_context");
            for definition in [
                tool_calls::peer_trace_definition(),
                tool_calls::wake_agent_definition(),
                tool_calls::clear_peer_context_definition(),
                tool_calls::role_context_definition(),
                tool_calls::agent_color_definition(),
                tool_calls::eject_context_definition(),
                tool_calls::spawn_subagent_definition(),
            ] {
                if let Some(tool) = tools
                    .iter_mut()
                    .find(|tool| tool["name"] == definition["name"])
                {
                    *tool = definition;
                } else {
                    tools.push(definition);
                }
            }
        }
    }
    pub fn recovering_send_call(&self) -> Option<&str> {
        self.running
            .as_ref()
            .filter(|call| matches!(call.name.as_str(), "send_message" | "wake_agent"))
            .map(|call| call.id.as_str())
    }
    pub fn recover_sends(
        &mut self,
        sender: &str,
        messages: &BTreeMap<(String, String), crate::runtime::Communication>,
    ) -> Vec<(String, String)> {
        let Some(call) = &self.running else {
            return vec![];
        };
        if !matches!(call.name.as_str(), "send_message" | "wake_agent") {
            return vec![];
        }
        let Some(message) = messages.get(&(sender.into(), call.id.clone())) else {
            return vec![];
        };
        let result = message.receipt();
        if result["wake_requested"].as_bool().unwrap_or(false) != (call.name == "wake_agent") {
            return vec![];
        }
        let call = self.running.take().unwrap();
        self.history.push(
            json!({"type":"function_call_output","call_id":call.id,"output":result.to_string()}),
        );
        vec![(
            "tool_result".into(),
            format!("{} ({})\n{}", call.name, call.id, result),
        )]
    }
    pub fn current_input_batch(&self) -> u64 {
        self.model_requests
    }
    pub fn recover_questions(
        &mut self,
        questions: &mut [crate::runtime::Question],
    ) -> Vec<(String, String)> {
        for q in questions.iter_mut() {
            if q.blocking && q.answer.is_none() && q.wait_outcome.is_none() {
                q.wait_outcome = Some("interrupted".into());
            }
        }
        let Some(call) = &self.running else {
            return vec![];
        };
        if call.name != "prompt_user" {
            return vec![];
        }
        let Some(question) = questions.iter().find(|q| q.call_ids.contains(&call.id)) else {
            return vec![];
        };
        let result = question.receipt();
        let call = self.running.take().unwrap();
        self.history.push(
            json!({"type":"function_call_output","call_id":call.id,"output":result.to_string()}),
        );
        vec![(
            "tool_result".into(),
            format!("{} ({})\n{}", call.name, call.id, result),
        )]
    }
    pub(crate) fn has_unfinished_execution(&self) -> bool {
        self.request_in_flight
            || self.running.is_some()
            || !self.parallel_running.is_empty()
            || !self.pending.is_empty()
            || self.compact_requested
            || self.compact_in_flight
    }
    pub fn recover(&mut self) -> Vec<(String, String)> {
        self.recover_interrupted(false)
    }
    pub(crate) fn recover_uncertain(&mut self) -> Vec<(String, String)> {
        self.recover_interrupted(true)
    }
    fn recover_interrupted(&mut self, uncertain: bool) -> Vec<(String, String)> {
        let mut entries = vec![];
        if self.compact_requested || self.compact_in_flight {
            let automatic = self.compact_automatic;
            if automatic {
                self.auto_oai_compact = false;
                self.auto_oai_compact_mini = false;
                self.auto_compact_preference_set = Some(true);
            }
            self.compact_automatic = false;
            self.compact_requested = false;
            self.compact_in_flight = false;
            self.compact_resume = false;
            entries.push(("notice".into(), "Compaction interrupted; the previous context is retained. Request compaction again to retry.".into()));
            if automatic {
                entries.push((
                    "notice".into(),
                    "Automatic compaction is off. Use /auto-oai-compact on or /auto-oai-compact-mini on to enable it again."
                        .into(),
                ));
            }
        }
        if !self.partial_text.is_empty() {
            self.history
                .push(json!({"role":"assistant","content":std::mem::take(&mut self.partial_text)}));
        }
        if self.request_in_flight {
            entries.push((
                "notice".into(),
                if uncertain {
                    "The saved model request was interrupted by an unclean shutdown. Later responses and tool effects may have occurred without being saved; inspect external state before retrying."
                } else {
                    "The model request was interrupted; no unfinished tool call was executed."
                }.into(),
            ));
            self.request_in_flight = false;
        }
        for call in self
            .running
            .take()
            .into_iter()
            .chain(std::mem::take(&mut self.parallel_running))
        {
            let result = json!({"error": if uncertain {
                "Interrupted. The action may have completed fully or partially; inspect state before retrying."
            } else {
                "Interrupted. The action may have partially completed; inspect state before retrying."
            }});
            self.history.push(json!({"type":"function_call_output","call_id":call.id,"output":result.to_string()}));
            entries.push((
                "tool_result".into(),
                format!("{} ({})\n{}", call.name, call.id, result),
            ));
        }
        while let Some(call) = self.pending.pop_front() {
            let result = json!({"error": if uncertain {
                "Outcome unknown after unclean shutdown. This saved pending action may already have executed; it was not replayed. Inspect external state before retrying."
            } else {
                "Not executed because the turn was interrupted."
            }});
            self.history.push(json!({"type":"function_call_output","call_id":call.id,"output":result.to_string()}));
            entries.push((
                "tool_result".into(),
                format!("{} ({})\n{}", call.name, call.id, result),
            ));
        }
        entries
    }

    pub fn user(&mut self, text: String) {
        self.history.push(json!({"role":"user","content":text}));
    }
    pub fn refresh_tools(&mut self) {
        if self.subagent.is_some() {
            return;
        }
        if let Some(tools) = self.tools.as_array_mut() {
            if !tools.iter().any(|tool| tool["name"] == "oai_compact") {
                tools.push(tool_calls::compaction_definition());
            }
            if !tools.iter().any(|tool| tool["name"] == "prompt_user") {
                tools.push(tool_calls::prompt_user_definition());
            }
        }
    }
    pub fn operator(&mut self, text: String) -> Vec<Value> {
        self.operator_with_images(text, "", &[])
    }
    pub fn operator_with_images(
        &mut self,
        text: String,
        session: &str,
        images: &[crate::images::Image],
    ) -> Vec<Value> {
        if self.compact_requested {
            self.compact_resume = true;
        }
        self.refresh_tools();
        let selected = if self.skill_base.is_some() {
            skills::selection::mentions(&text, &self.skills)
        } else {
            vec![]
        };
        if images.is_empty() {
            self.user(text);
        } else {
            let mut content = vec![];
            if !text.is_empty() {
                content.push(json!({"type":"input_text", "text":text}));
            }
            for image in images {
                content.push(json!({"type":"input_text", "text":format!("[{}]", image.label)}));
                content.push(json!({"type":"input_image", "image_url":crate::images::ImageStore::reference(session, image), "detail":"auto"}));
            }
            self.history.push(json!({"role":"user", "content":content}));
        }
        let mut entries = vec![];
        for selection in selected {
            let (content, event) = match selection {
                Ok(id) => {
                    let loaded = skills::loaded(&id, &self.skills[&id]);
                    (
                        format!("Operator-selected skill:\n{loaded}"),
                        json!({"event":"loaded", "skill":loaded}),
                    )
                }
                Err(error) => (
                    format!("Skill selection failed: {error}"),
                    json!({"event":"error", "error":error}),
                ),
            };
            self.history
                .push(json!({"role":"developer","content":content}));
            entries.push(event);
        }
        entries
    }
    pub fn request_count(&self) -> u64 {
        self.model_requests
    }
    pub fn request_in_flight(&self) -> bool {
        self.request_in_flight
    }
    pub fn next_input_batch(&self) -> u64 {
        self.model_requests + 1
    }
    pub fn has_pending_tools(&self) -> bool {
        !self.pending.is_empty() || !self.parallel_running.is_empty()
    }
    pub(crate) fn has_parallel_tools(&self) -> bool {
        !self.parallel_running.is_empty()
    }
    fn refresh_request_profile(&mut self, hub: &Hub, id: &str) -> Result<()> {
        self.profile = hub.profile(id)?;
        if let Some(model) = self.profile["model"].as_str() {
            self.model = model.to_owned();
        }
        Ok(())
    }
    // Returns whether another step is needed. Queued input is applied before
    // the next model request, after this response's tool calls have finished.
    pub async fn step(
        &mut self,
        client: &Client,
        tools: &Tools,
        hub: &Hub,
        id: &str,
    ) -> Result<bool> {
        self.ensure_peer_trace_tool();
        self.schedule_auto_compaction(hub, id, true)?;
        if self.compact_requested && self.pending.is_empty() {
            self.refresh_request_profile(hub, id)?;
            return self.compact(client, hub, id).await;
        }
        let Some(call) = self.pending.pop_front() else {
            self.model_requests += 1;
            match hub.apply_inbox(id, self) {
                Ok(true) => {}
                Ok(false) => {
                    self.model_requests -= 1;
                    return Ok(false);
                }
                Err(error) => {
                    self.model_requests -= 1;
                    return Err(error);
                }
            }
            self.refresh_request_profile(hub, id)?;
            self.request_in_flight = true;
            hub.checkpoint(id, self)?;
            let instructions = self.stable_instructions();
            let materialized = self.provider_input(hub, id).await?;
            // Borrow history and append identity/role context after the cache
            // boundaries. No automatic peer-roster scan or disk wait.
            let cache_plan = self.cache_plan();
            let next_boundary = cache_plan.next();
            let context = hub.request_context(id)?;
            let input = crate::request_context::Input::new(
                materialized.as_deref().unwrap_or(&self.history),
                context.clone(),
            )
            .with_cache(cache_plan);
            let request_only = serde_json::to_value(crate::request_context::Input::new(&[], context))?;
            hub.record_provider_observation(id, json!({"type":"boid.request_prepared",
                "request_metadata":crate::api::request_metadata(
                    &self.model, &instructions, &self.tools, &self.profile)?,
                "request_only_input":request_only[0],
                "history_items":self.history.len(),
                "cache":self.cache_plan().trace_summary(),
                "image_references_materialized":self.has_image_refs(),
                "model_request_index":self.model_requests}));
            let mut streams: BTreeMap<String, String> = BTreeMap::new();
            let mut unvalidated_items = 0usize;
            let mut argument_entries = BTreeMap::new();
            let partial = &mut self.partial_text;
            let context_usage = &mut self.context_usage;
            let output = client
                .respond_with(
                    &input,
                    self.tools.clone(),
                    &self.model,
                    &instructions,
                    &self.profile,
                    |event| {
                        let event_type = event["type"].as_str().unwrap_or("");
                        if event_type == "response.output_item.done" {
                            unvalidated_items += 1;
                        } else if event_type == "response.completed" {
                            // The validated items will appear in the next model-history checkpoint.
                            unvalidated_items = 0;
                        } else if event_type == "boid.request_retry" && unvalidated_items > 0 {
                            hub.record_provider_observation(id, json!({
                                "type":"boid.trace_gap",
                                "reason":"rejected_attempt_item_content_not_retained",
                                "item_count":unvalidated_items,
                                "next_attempt":event.get("next_attempt"),
                            }));
                            unvalidated_items = 0;
                        }
                        if let Some(observation) = trace_provider_event(event) {
                            hub.record_provider_observation(id, observation);
                        }
                        if event_type == "boid.request_failure" {
                            hub.retry_wait(id, event["failure"]["retry_delay_ms"].as_u64());
                        } else if event_type == "boid.request_start" {
                            hub.retry_wait(id, None);
                        }
                        if event_type == "boid.request_retry" {
                            // Keep failed display entries as evidence, separated
                            // from the replacement attempt by a retry notice.
                            partial.clear();
                            streams.clear();
                            argument_entries.clear();
                            hub.abandon_response_attempt(
                                id,
                                event["next_attempt"].as_u64().unwrap_or(0),
                                event["max_attempts"].as_u64().unwrap_or(0),
                            );
                            return;
                        }
                        #[cfg(test)]
                        if event_type == "response.completed" {
                            client.test_handoff_mark("response_observed");
                        }
                        if matches!(event_type, "response.completed" | "response.incomplete") {
                            *context_usage = ContextUsage::from_event(event);
                        }
                        let kind = match event_type {
                            "response.output_text.delta" | "response.refusal.delta" => "assistant",
                            "response.reasoning_summary_text.delta" => "reasoning",
                            "response.function_call_arguments.delta" => "tool_arguments",
                            _ => return,
                        };
                        let text = event["delta"].as_str().unwrap_or("");
                        let key = format!(
                            "{kind}:{}:{}",
                            event["output_index"], event["summary_index"]
                        );
                        let entry = streams
                            .entry(key)
                            .or_insert_with(|| hub.entry(id, kind, ""));
                        hub.delta(id, entry, text);
                        if kind == "tool_arguments" {
                            if let Some(item_id) = event["item_id"].as_str() {
                                argument_entries.insert(item_id.to_owned(), entry.clone());
                            }
                        }
                        if kind == "assistant" {
                            partial.push_str(text);
                        }
                    },
                )
                .await?;
            self.cache_boundary = next_boundary;
            self.partial_text.clear();
            self.request_in_flight = false;
            let calls: Result<VecDeque<_>> = output
                .iter()
                .filter(|item| item["type"] == "function_call")
                .map(|item| {
                    let field = |name| -> Result<String> {
                        Ok(item[name]
                            .as_str()
                            .context("Invalid function call from API.")?
                            .into())
                    };
                    Ok(Call {
                        id: field("call_id")?,
                        name: field("name")?,
                        arguments: field("arguments")?,
                        argument_entry: item["id"]
                            .as_str()
                            .and_then(|item_id| argument_entries.remove(item_id)),
                    })
                })
                .collect();
            self.pending = calls?;
            self.history.extend(output);
            // A completed final response may also cross the threshold. Compact
            // it without starting another inference. Tool calls finish first.
            self.schedule_auto_compaction(hub, id, false)?;
            hub.checkpoint(id, self)?;
            return Ok(!self.pending.is_empty() || self.compact_requested);
        };
        if parallel::eligible(&call.name)
            && self
                .pending
                .front()
                .is_some_and(|next| parallel::eligible(&next.name))
        {
            self.pending.push_front(call);
            return self.run_parallel(client, tools, hub, id).await;
        }
        let sender_entry = hub.entry_replacing(
            id,
            "tool_call",
            format!("{} ({})\n{}", call.name, call.id, call.arguments),
            call.argument_entry.clone(),
        );
        self.running = Some(call);
        if !hub.claim_tool(id, self)? {
            self.pending.push_front(self.running.take().unwrap());
            return Ok(true);
        }
        let call = self.running.as_ref().expect("running call");
        #[cfg(test)]
        client.test_handoff_mark("tool_dispatch");
        let result = if self.subagent.is_some()
            && !matches!(
                call.name.as_str(),
                "read_peer_trace" | "submit_subagent_findings"
            ) {
            json!({"error":"This subagent cannot use that tool."})
        } else {
            match call.name.as_str() {
                "spawn_subagent" => hub
                    .spawn_subagent(id, &call.id, &call.arguments)
                    .unwrap_or_else(|error| json!({"error":error.to_string()})),
                "submit_subagent_findings" => hub
                    .submit_subagent_findings(id, &call.arguments)
                    .unwrap_or_else(|error| json!({"error":error.to_string()})),
                "oai_compact" => match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(value) if value == json!({}) => {
                        self.compact_requested = true;
                        self.compact_resume = true;
                        json!({"queued":true,"message":"Compaction will run after the current tool batch."})
                    }
                    _ => json!({"error":"oai_compact expects an empty JSON object."}),
                },
                "list_skills" => {
                    json!({"skills":skills::catalog::list(&self.skills), "warnings":self.skill_warnings})
                }
                "read_skill" => skills::read(&self.skills, &call.arguments),
                "list_agents" => hub.peers(),
                "eject_context" => match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(value) if value == json!({}) => hub
                        .eject_context(id)
                        .unwrap_or_else(|error| json!({"error":error.to_string()})),
                    _ => json!({"error":"eject_context expects an empty JSON object."}),
                },
                "set_agent_color" => hub
                    .set_agent_color(id, &call.arguments)
                    .unwrap_or_else(|error| json!({"error":error.to_string()})),
                "set_role_context" | "set_working_context" => hub
                    .set_working_context(id, &call.arguments)
                    .unwrap_or_else(|error| json!({"error":error.to_string()})),
                "prompt_user" => {
                    match serde_json::from_str::<crate::runtime::PromptArgs>(&call.arguments) {
                        Ok(args) => hub
                            .prompt_user(id, &call.id, args)
                            .await
                            .unwrap_or_else(|error| json!({"error":error.to_string()})),
                        Err(error) => json!({"error":error.to_string()}),
                    }
                }
                "read_peer_trace" => hub.read_peer_trace(id, &call.arguments),
                "clear_peer_context_first_half" => hub
                    .clear_peer_context_first_half(id, &call.arguments)
                    .await
                    .unwrap_or_else(|error| json!({"error":error.to_string()})),
                "wake_agent" => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Wake {
                        to: String,
                        text: String,
                    }
                    match serde_json::from_str::<Wake>(&call.arguments) {
                        Ok(wake) => hub
                            .wake_peer(id, &wake.to, &wake.text, &call.id, &sender_entry)
                            .unwrap_or_else(|error| json!({"error":error.to_string()})),
                        Err(error) => json!({"error":error.to_string()}),
                    }
                }
                "send_message" => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Message {
                        to: String,
                        text: String,
                        #[serde(default)]
                        urgency: Option<crate::runtime::Urgency>,
                    }
                    match serde_json::from_str::<Message>(&call.arguments) {
                        Ok(message) => hub
                            .send_communication(
                                id,
                                &message.to,
                                &message.text,
                                message.urgency.unwrap_or_default(),
                                &call.id,
                                &sender_entry,
                            )
                            .unwrap_or_else(|e| json!({"error":e.to_string()})),
                        Err(error) => json!({"error":error.to_string()}),
                    }
                }
                _ => tool_calls::execute(tools, &call.name, &call.arguments).await,
            }
        };
        #[cfg(test)]
        client.test_handoff_mark("tool_return");
        let call = self.running.take().expect("running call");
        self.finish(call, result, hub, id)?;
        Ok(true)
    }
    pub fn interrupt(&mut self, hub: &Hub, id: &str) {
        // Retain a receipt for a question already posted before cancellation.
        if self
            .running
            .as_ref()
            .is_some_and(|call| call.name == "prompt_user")
        {
            if let Err(error) = hub.recover_questions(id, self) {
                hub.persistence_fault(id, error);
            }
            return;
        }
        let entries = self.recover();
        if let Err(error) = hub.checkpoint_entries(id, self, entries) {
            hub.persistence_fault(id, error);
            return;
        }
    }
    fn finish(&mut self, call: Call, output: Value, hub: &Hub, id: &str) -> Result<()> {
        self.history.push(
            json!({"type":"function_call_output","call_id":call.id,"output":output.to_string()}),
        );
        hub.checkpoint_entries(
            id,
            self,
            vec![(
                "tool_result".into(),
                format!("{} ({})\n{}", call.name, call.id, output),
            )],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod subagent_dispatch_tests {
    use super::*;
    use crate::runtime::{Create, Hub};
    #[tokio::test]
    async fn report_tool_dispatch_persists_notice_and_stops_child() {
        let state = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let hub = Hub::open(Client::test_client(), state.path().to_owned()).unwrap();
        let make = || Create {
            name: String::new(),
            cwd: work.path().to_string_lossy().into(),
            message: String::new(),
        };
        let parent = hub.create(make()).unwrap();
        let target = hub.create(make()).unwrap();
        let child = hub.create(make()).unwrap();
        let mut session = Session::new(
            "test".into(),
            "review".into(),
            json!([
                tool_calls::peer_trace_definition(),
                tool_calls::submit_subagent_findings_definition()
            ]),
            format!("child {}", child.id),
        );
        session.subagent = Some(SubagentScope {
            parent_id: parent.id.clone(),
            target_id: target.id,
            template: "trajectory_review".into(),
            call_id: "fixture-call".into(),
            authorization_entry: "fixture-user-entry".into(),
            arguments_digest: "fixture".into(),
        });
        session.pending.push_back(Call {
            id: "report-call".into(),
            name: "submit_subagent_findings".into(),
            arguments: json!({"report":"Review: no supported defect. Target index 1."}).to_string(),
            argument_entry: None,
        });
        hub.checkpoint(&child.id, &session).unwrap();
        let tools = Tools::new(work.path()).unwrap();
        assert!(
            session
                .step(&Client::test_client(), &tools, &hub, &child.id)
                .await
                .unwrap()
        );
        let view = hub.view(&child.id).unwrap();
        assert!(
            view.entries
                .iter()
                .any(|entry| entry.kind == "tool_result" && entry.text.contains("subagent_status"))
        );
        let report = state
            .path()
            .join("subagent-findings")
            .join(format!("{}.json", child.id));
        assert!(report.exists());
        let parent_view = hub.view(&parent.id).unwrap();
        assert!(
            parent_view.entries.iter().any(|entry| entry.kind == "peer"
                && entry.text.contains("Trajectory-review findings saved"))
        );
        hub.shutdown().await;
    }
}
