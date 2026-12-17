//! Streaming plumbing: the SSE driver (§7.2) and response assembly.

use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use dg_types::event::DeltaSink;
use dg_types::{
    ChatRequest, Endpoint, ErrorClass, ModelError, Opaque, Protocol, RawUsage, StopReason,
    StreamEvent, ToolCall,
};
use futures_core::Stream;
use futures_util::StreamExt;
use futures_util::stream;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::ProviderSettings;
use crate::errors;
use crate::http::HttpClient;
use crate::sse::{SseEvent, SseParser};
use crate::{anthropic, gemini, openai_chat, openai_responses, quirks};

/// Boxed stream of decoded provider events.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ModelError>> + Send>>;

/// Protocol-dispatched incremental decoder.
pub enum Decoder {
    Chat(Box<openai_chat::Decoder>),
    Responses(Box<openai_responses::Decoder>),
    Anthropic(Box<anthropic::Decoder>),
    Gemini(Box<gemini::Decoder>),
}

impl Decoder {
    /// Creates the decoder for a protocol.
    #[must_use]
    pub fn new(protocol: Protocol, ep: &Endpoint, req: &ChatRequest) -> Self {
        match protocol {
            Protocol::OpenaiChat => Self::Chat(Box::new(openai_chat::Decoder::new(ep, req))),
            Protocol::OpenaiResponses => {
                Self::Responses(Box::new(openai_responses::Decoder::new(ep, req)))
            }
            Protocol::Anthropic => Self::Anthropic(Box::new(anthropic::Decoder::new(ep, req))),
            Protocol::Gemini => Self::Gemini(Box::new(gemini::Decoder::new(ep, req))),
        }
    }

    fn handle(&mut self, event: &SseEvent) -> Vec<Result<StreamEvent, ModelError>> {
        match self {
            Self::Chat(decoder) => decoder.handle(&event.data),
            Self::Responses(decoder) => decoder.handle(&event.event, &event.data),
            Self::Anthropic(decoder) => decoder.handle(&event.event, &event.data),
            Self::Gemini(decoder) => decoder.handle(&event.data),
        }
    }

    fn finish(&mut self) -> Vec<Result<StreamEvent, ModelError>> {
        match self {
            Self::Chat(decoder) => decoder.finish(),
            Self::Responses(decoder) => decoder.finish(),
            Self::Anthropic(decoder) => decoder.finish(),
            Self::Gemini(decoder) => decoder.finish(),
        }
    }
}

struct DriveState<S> {
    bytes: Pin<Box<S>>,
    parser: SseParser,
    decoder: Decoder,
    pending: VecDeque<Result<StreamEvent, ModelError>>,
    cancel: CancellationToken,
    idle: Duration,
    finished: bool,
}

/// Drives a raw HTTP byte stream through the SSE parser and protocol decoder.
///
/// Cancellation and idle-silence timeouts are surfaced as `ModelError`s with the
/// `cancelled` / `timeout` classes so the executor can classify them (§7.6).
pub fn drive<S>(
    bytes: S,
    decoder: Decoder,
    cancel: CancellationToken,
    idle: Duration,
) -> EventStream
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    let state = DriveState {
        bytes: Box::pin(bytes),
        parser: SseParser::new(),
        decoder,
        pending: VecDeque::new(),
        cancel,
        idle,
        finished: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.pending.pop_front() {
                return Some((item, state));
            }
            if state.finished {
                return None;
            }
            if state.cancel.is_cancelled() {
                state.finished = true;
                return Some((
                    Err(ModelError::new(ErrorClass::Cancelled, "stream cancelled")),
                    state,
                ));
            }
            match tokio::time::timeout(state.idle, state.bytes.next()).await {
                Err(_) => {
                    state.finished = true;
                    return Some((
                        Err(ModelError::new(
                            ErrorClass::Timeout,
                            format!("provider stream was silent for {}s", state.idle.as_secs()),
                        )),
                        state,
                    ));
                }
                Ok(None) => {
                    let events = state.parser.finish();
                    for event in events {
                        state.pending.extend(state.decoder.handle(&event));
                    }
                    state.pending.extend(state.decoder.finish());
                    state.finished = true;
                }
                Ok(Some(Err(err))) => {
                    state.finished = true;
                    return Some((
                        Err(errors::classify_stream_read(
                            &err.to_string(),
                            "stream read",
                        )),
                        state,
                    ));
                }
                Ok(Some(Ok(chunk))) => {
                    let events = state.parser.push(&chunk);
                    for event in events {
                        state.pending.extend(state.decoder.handle(&event));
                    }
                }
            }
        }
    }))
}

/// Opens a streaming request and returns the decoded event stream.
pub async fn open_stream(
    client: &HttpClient,
    settings: &ProviderSettings,
    ep: &Endpoint,
    key: &str,
    req: ChatRequest,
    cancel: CancellationToken,
) -> Result<EventStream, ModelError> {
    let http = client.client_for(Some(&ep.quirks), settings)?;
    let auth = quirks::auth_parts(ep.protocol, &ep.quirks, key);

    let (url, body, mut query) = match ep.protocol {
        Protocol::OpenaiChat => (
            openai_chat::stream_url(ep, &req),
            openai_chat::build_body(ep, &req)?,
            Vec::new(),
        ),
        Protocol::OpenaiResponses => (
            openai_responses::stream_url(ep, &req),
            openai_responses::build_body(ep, &req)?,
            Vec::new(),
        ),
        Protocol::Anthropic => (
            anthropic::stream_url(ep, &req),
            anthropic::build_body(ep, &req)?,
            Vec::new(),
        ),
        Protocol::Gemini => (
            gemini::stream_url(ep, &req),
            gemini::build_body(ep, &req)?,
            vec![("alt".to_owned(), "sse".to_owned())],
        ),
    };
    query.extend(auth.query);

    let mut headers = auth.headers;
    headers.extend(extra_headers(ep));

    let response = client
        .send_stream(
            &http,
            crate::http::StreamRequest {
                url: &url,
                headers: &headers,
                query: &query,
                body: &body,
                cancel: &cancel,
                protocol: ep.protocol,
            },
        )
        .await?;
    let idle = quirks::stream_idle_timeout(&ep.quirks, settings.stream_idle_timeout_s);
    let decoder = Decoder::new(ep.protocol, ep, &req);
    Ok(drive(response.bytes_stream(), decoder, cancel, idle))
}

/// Static headers configured on the endpoint (`headers_json`, §7.1).
fn extra_headers(ep: &Endpoint) -> Vec<(String, String)> {
    let Some(map) = ep.headers.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, value)| value.as_str().map(|text| (name.clone(), text.to_owned())))
        .collect()
}

/// Feeds buffered SSE payloads through parser + decoder and assembles the response.
///
/// Used by the golden fixtures of §20.4 and by the settings "test endpoint" action.
pub async fn decode_chunks(
    protocol: Protocol,
    ep: &Endpoint,
    req: &ChatRequest,
    chunks: Vec<Vec<u8>>,
    idle: Duration,
) -> Result<Assembled, ModelError> {
    let bytes = futures_util::stream::iter(
        chunks
            .into_iter()
            .map(|chunk| Ok::<Bytes, reqwest::Error>(Bytes::from(chunk))),
    );
    let decoder = Decoder::new(protocol, ep, req);
    let events = drive(bytes, decoder, CancellationToken::new(), idle);
    collect(events, None, "fixture").await
}

/// Builds an event stream from a fixed script (mock provider, §20.4).
pub fn scripted_stream(items: Vec<Result<StreamEvent, ModelError>>) -> EventStream {
    Box::pin(stream::iter(items))
}

/// Event stream that never yields (used to exercise cancellation and timeouts).
pub fn pending_stream() -> EventStream {
    Box::pin(stream::pending())
}

/// Assembled model response, built from the decoded event stream.
#[derive(Debug, Clone)]
pub struct Assembled {
    pub text: String,
    pub reasoning: Option<String>,
    pub opaques: Vec<Opaque>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<RawUsage>,
    pub stop: StopReason,
}

impl Default for Assembled {
    fn default() -> Self {
        Self {
            text: String::new(),
            reasoning: None,
            opaques: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            stop: StopReason::EndTurn,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct PartialCall {
    call_id: String,
    name: String,
    args: String,
}

/// Consumes an event stream into a complete response.
///
/// Deltas are forwarded to `deltas` (ephemeral events, §5.2) as they arrive.
pub async fn collect(
    mut events: EventStream,
    deltas: Option<Arc<dyn DeltaSink>>,
    call_id: &str,
) -> Result<Assembled, ModelError> {
    let mut assembled = Assembled::default();
    let mut partials: BTreeMap<u32, PartialCall> = BTreeMap::new();
    while let Some(item) = events.next().await {
        let event = item?;
        if let Some(sink) = deltas.as_ref() {
            sink.on_delta(call_id, &event);
        }
        match event {
            StreamEvent::TextDelta(delta) => assembled.text.push_str(&delta),
            StreamEvent::ReasoningDelta(delta) => {
                assembled
                    .reasoning
                    .get_or_insert_with(String::new)
                    .push_str(&delta);
            }
            StreamEvent::ReasoningOpaque(opaque) => assembled.opaques.push(opaque),
            StreamEvent::ToolCallStart {
                index,
                call_id,
                name,
            } => {
                let entry = partials.entry(index).or_default();
                entry.call_id = call_id;
                entry.name = name;
            }
            StreamEvent::ToolCallArgsDelta { index, fragment } => {
                partials.entry(index).or_default().args.push_str(&fragment);
            }
            StreamEvent::ToolCallEnd { index } => {
                if let Some(call) = partials.remove(&index) {
                    assembled.tool_calls.push(finish_call(call));
                }
            }
            StreamEvent::Usage(usage) => assembled.usage = Some(usage),
            StreamEvent::Done { stop } => {
                assembled.stop = stop;
                break;
            }
        }
    }
    for (_, call) in std::mem::take(&mut partials) {
        assembled.tool_calls.push(finish_call(call));
    }
    if assembled.reasoning.as_deref() == Some("") {
        assembled.reasoning = None;
    }
    Ok(assembled)
}

fn finish_call(call: PartialCall) -> ToolCall {
    let call_id = if call.call_id.is_empty() {
        crate::convert::synthetic_call_id()
    } else {
        call.call_id
    };
    match serde_json::from_str::<Value>(&call.args) {
        Ok(arguments) if !call.args.trim().is_empty() => ToolCall {
            call_id,
            name: call.name,
            arguments,
            raw_arguments: call.args,
            invalid_args: false,
        },
        _ => ToolCall {
            call_id,
            name: call.name,
            arguments: Value::Null,
            invalid_args: !call.args.trim().is_empty(),
            raw_arguments: call.args,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_call_flags_invalid_json() {
        let call = finish_call(PartialCall {
            call_id: "c1".to_owned(),
            name: "read_file".to_owned(),
            args: "{not json".to_owned(),
        });
        assert!(call.invalid_args);
        assert_eq!(call.arguments, Value::Null);

        let call = finish_call(PartialCall {
            call_id: "c2".to_owned(),
            name: "read_file".to_owned(),
            args: "{\"path\":\"a.txt\"}".to_owned(),
        });
        assert!(!call.invalid_args);
        assert_eq!(call.arguments["path"], "a.txt");
    }
}
