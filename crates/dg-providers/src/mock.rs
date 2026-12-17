//! Scripted provider for the agent-loop tests and `dg-cli --mock` (§20.4).
//!
//! A scenario is an ordered list of [`MockStep`]s; each step is matched against the
//! incoming request (`when`) or taken in order, and yields a scripted stream.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use dg_types::{
    BoxStream, ChatRequest, Endpoint, ErrorClass, ModelError, Protocol, Provider, RawUsage,
    RemoteModel, Role, StopReason, StreamEvent,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// One scripted stream event.
#[derive(Clone, Debug)]
pub enum MockEvent {
    Text(String),
    Reasoning(String),
    Tool {
        name: String,
        args: Value,
        call_id: Option<String>,
    },
    /// A tool call whose arguments are sent verbatim (used for invalid-JSON cases).
    ToolRaw {
        name: String,
        raw_args: String,
    },
    Usage(RawUsage),
    DelayMs(u64),
    /// Never produces another event; ends only through cancellation.
    Hang,
    Error(ModelError),
}

/// Condition that selects a step for a request.
#[derive(Clone, Debug)]
pub enum MockMatch {
    LastUserContains(String),
    SystemContains(String),
}

/// One scripted model response.
#[derive(Clone, Debug, Default)]
pub struct MockStep {
    pub when: Option<MockMatch>,
    pub events: Vec<MockEvent>,
    pub stop: Option<StopReason>,
}

impl MockStep {
    /// Streams `t` as text.
    #[must_use]
    pub fn text(t: &str) -> Self {
        Self {
            events: vec![MockEvent::Text(t.to_owned())],
            ..Self::default()
        }
    }

    /// Emits one tool call.
    #[must_use]
    pub fn tool(name: &str, args: Value) -> Self {
        Self::tools(vec![(name, args)])
    }

    /// Emits several tool calls in one response.
    #[must_use]
    pub fn tools(calls: Vec<(&str, Value)>) -> Self {
        Self {
            events: calls
                .into_iter()
                .map(|(n, a)| MockEvent::Tool {
                    name: n.to_owned(),
                    args: a,
                    call_id: None,
                })
                .collect(),
            ..Self::default()
        }
    }

    /// Emits one tool call with an explicit provider call id.
    #[must_use]
    pub fn tool_with_id(name: &str, args: Value, id: &str) -> Self {
        Self {
            events: vec![MockEvent::Tool {
                name: name.to_owned(),
                args,
                call_id: Some(id.to_owned()),
            }],
            ..Self::default()
        }
    }

    /// Matches the compaction request (see `dg_agents::compaction::SUMMARY_TRIGGER`).
    #[must_use]
    pub fn summary(text: &str) -> Self {
        Self {
            when: Some(MockMatch::LastUserContains("COMPACTION REQUEST".to_owned())),
            ..Self::text(text)
        }
    }

    /// Chains one more event onto this step.
    #[must_use]
    pub fn with(mut self, e: MockEvent) -> Self {
        self.events.push(e);
        self
    }

    /// Parses a scenario: a JSON array of steps, each step an array of event objects.
    ///
    /// Accepted event keys: `text`, `reasoning`, `tool{name,args,call_id?}`,
    /// `tool_raw{name,raw_args}`, `delay_ms`, `hang`, `error{class,message,status?,retry_after?}`,
    /// `usage{...}`, `stop`.
    pub fn from_json(src: &str) -> Result<Vec<Self>, String> {
        let value: Value = serde_json::from_str(src)
            .map_err(|e| format!("the scenario is not valid JSON: {e}"))?;
        let steps = value
            .as_array()
            .ok_or_else(|| "the scenario must be a JSON array of steps".to_owned())?;
        let mut out = Vec::with_capacity(steps.len());
        for (i, step) in steps.iter().enumerate() {
            let events = step
                .as_array()
                .ok_or_else(|| format!("step {i} must be an array of event objects"))?;
            let mut mock = MockStep::default();
            for (j, ev) in events.iter().enumerate() {
                let obj = ev
                    .as_object()
                    .ok_or_else(|| format!("step {i} event {j} must be an object"))?;
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    mock.events.push(MockEvent::Text(t.to_owned()));
                } else if let Some(t) = obj.get("reasoning").and_then(Value::as_str) {
                    mock.events.push(MockEvent::Reasoning(t.to_owned()));
                } else if let Some(tool) = obj.get("tool") {
                    let name = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("step {i} event {j}: `tool.name` is required"))?;
                    let call_id = tool
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    match tool.get("args") {
                        Some(Value::String(raw)) => mock.events.push(MockEvent::ToolRaw {
                            name: name.to_owned(),
                            raw_args: raw.clone(),
                        }),
                        Some(args) => mock.events.push(MockEvent::Tool {
                            name: name.to_owned(),
                            args: args.clone(),
                            call_id,
                        }),
                        None => {
                            return Err(format!("step {i} event {j}: `tool.args` is required"));
                        }
                    }
                } else if let Some(tool) = obj.get("tool_raw") {
                    let name = tool.get("name").and_then(Value::as_str).ok_or_else(|| {
                        format!("step {i} event {j}: `tool_raw.name` is required")
                    })?;
                    let raw_args =
                        tool.get("raw_args")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                format!("step {i} event {j}: `tool_raw.raw_args` is required")
                            })?;
                    mock.events.push(MockEvent::ToolRaw {
                        name: name.to_owned(),
                        raw_args: raw_args.to_owned(),
                    });
                } else if let Some(ms) = obj.get("delay_ms").and_then(Value::as_u64) {
                    mock.events.push(MockEvent::DelayMs(ms));
                } else if obj.get("hang").and_then(Value::as_bool).unwrap_or(false) {
                    mock.events.push(MockEvent::Hang);
                } else if let Some(err) = obj.get("error") {
                    let class = err
                        .get("class")
                        .and_then(Value::as_str)
                        .and_then(ErrorClass::from_name)
                        .ok_or_else(|| format!("step {i} event {j}: unknown `error.class`"))?;
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("injected error")
                        .to_owned();
                    let mut model_error = ModelError::new(class, message);
                    if let Some(status) = err.get("status").and_then(Value::as_u64) {
                        model_error = model_error.with_status(u16::try_from(status).unwrap_or(0));
                    }
                    if let Some(seconds) = err.get("retry_after").and_then(Value::as_u64) {
                        model_error = model_error.with_retry_after(seconds);
                    }
                    mock.events.push(MockEvent::Error(model_error));
                } else if let Some(u) = obj.get("usage") {
                    mock.events.push(MockEvent::Usage(RawUsage {
                        input_uncached: u
                            .get("input_uncached")
                            .or_else(|| u.get("input"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        cache_read: u.get("cache_read").and_then(Value::as_u64).unwrap_or(0),
                        cache_write: u.get("cache_write").and_then(Value::as_u64).unwrap_or(0),
                        output: u.get("output").and_then(Value::as_u64).unwrap_or(0),
                        reasoning: u.get("reasoning").and_then(Value::as_u64).unwrap_or(0),
                    }));
                } else if let Some(stop) = obj.get("stop").and_then(Value::as_str) {
                    mock.stop = Some(match stop {
                        "end_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "stop_sequence" => StopReason::StopSequence,
                        "content_filter" => StopReason::ContentFilter,
                        other => return Err(format!("step {i} event {j}: unknown stop `{other}`")),
                    });
                } else {
                    return Err(format!("step {i} event {j}: unknown event keys"));
                }
            }
            out.push(mock);
        }
        Ok(out)
    }
}

/// A provider that replays scripted steps (§20.4).
pub struct MockProvider {
    protocol: Protocol,
    steps: Mutex<Vec<MockStep>>,
    fallback: String,
    requests: Mutex<Vec<ChatRequest>>,
}

impl MockProvider {
    /// Creates a mock provider for `protocol` that consumes `steps` in order.
    #[must_use]
    pub fn new(protocol: Protocol, steps: Vec<MockStep>) -> Self {
        Self {
            protocol,
            steps: Mutex::new(steps),
            fallback: "done".to_owned(),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Overrides the text used when the script runs dry.
    #[must_use]
    pub fn with_fallback(mut self, text: &str) -> Self {
        self.fallback = text.to_owned();
        self
    }

    /// Every request received so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.steps_lock_requests()
    }

    fn steps_lock_requests(&self) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn next_step(&self, req: &ChatRequest) -> MockStep {
        let mut steps = self
            .steps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(dg_types::Message::plain_text)
            .unwrap_or_default();
        let sys = req.system.join("\n");
        let hit = |s: &MockStep| match &s.when {
            Some(MockMatch::LastUserContains(x)) => last_user.contains(x.as_str()),
            Some(MockMatch::SystemContains(x)) => sys.contains(x.as_str()),
            None => false,
        };
        if let Some(i) = steps.iter().position(hit) {
            return steps.remove(i);
        }
        if let Some(i) = steps.iter().position(|s| s.when.is_none()) {
            return steps.remove(i);
        }
        MockStep::text(&self.fallback)
    }
}

enum Item {
    Ev(Result<StreamEvent, ModelError>),
    Delay(u64),
    Hang,
}

fn lower(step: MockStep) -> Vec<Item> {
    let has_tool = step
        .events
        .iter()
        .any(|e| matches!(e, MockEvent::Tool { .. } | MockEvent::ToolRaw { .. }));
    let mut out = Vec::new();
    let mut idx = 0u32;
    for e in step.events {
        match e {
            MockEvent::Text(t) => out.push(Item::Ev(Ok(StreamEvent::TextDelta(t)))),
            MockEvent::Reasoning(t) => out.push(Item::Ev(Ok(StreamEvent::ReasoningDelta(t)))),
            MockEvent::Tool {
                name,
                args,
                call_id,
            } => {
                let id = call_id.unwrap_or_else(|| format!("call_{}", dg_types::new_ulid()));
                out.push(Item::Ev(Ok(StreamEvent::ToolCallStart {
                    index: idx,
                    call_id: id,
                    name,
                })));
                out.push(Item::Ev(Ok(StreamEvent::ToolCallArgsDelta {
                    index: idx,
                    fragment: args.to_string(),
                })));
                out.push(Item::Ev(Ok(StreamEvent::ToolCallEnd { index: idx })));
                idx += 1;
            }
            MockEvent::ToolRaw { name, raw_args } => {
                out.push(Item::Ev(Ok(StreamEvent::ToolCallStart {
                    index: idx,
                    call_id: format!("call_{}", dg_types::new_ulid()),
                    name,
                })));
                out.push(Item::Ev(Ok(StreamEvent::ToolCallArgsDelta {
                    index: idx,
                    fragment: raw_args,
                })));
                out.push(Item::Ev(Ok(StreamEvent::ToolCallEnd { index: idx })));
                idx += 1;
            }
            MockEvent::Usage(u) => out.push(Item::Ev(Ok(StreamEvent::Usage(u)))),
            MockEvent::DelayMs(ms) => out.push(Item::Delay(ms)),
            MockEvent::Hang => out.push(Item::Hang),
            MockEvent::Error(e) => out.push(Item::Ev(Err(e))),
        }
    }
    let stop = step.stop.unwrap_or(if has_tool {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    });
    out.push(Item::Ev(Ok(StreamEvent::Done { stop })));
    out
}

#[async_trait]
impl Provider for MockProvider {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    async fn list_models(
        &self,
        _ep: &Endpoint,
        _key: &str,
    ) -> Result<Vec<RemoteModel>, ModelError> {
        Ok(vec![])
    }

    async fn stream(
        &self,
        _ep: &Endpoint,
        _key: &str,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<StreamEvent>, ModelError> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(req.clone());
        let items: VecDeque<Item> = lower(self.next_step(&req)).into();
        Ok(Box::pin(futures_util::stream::unfold(
            (items, cancel),
            |(mut q, cancel)| async move {
                loop {
                    match q.pop_front()? {
                        Item::Ev(e) => return Some((e, (q, cancel))),
                        Item::Delay(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                        Item::Hang => {
                            cancel.cancelled().await;
                            return Some((
                                Err(ModelError::new(ErrorClass::Cancelled, "cancelled")),
                                (VecDeque::new(), cancel),
                            ));
                        }
                    }
                }
            },
        )))
    }
}
