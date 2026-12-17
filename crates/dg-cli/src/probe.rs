//! `dg-cli probe` — live checks for the phase-1 `[TBV]` items (§23.2) against a real endpoint.
//!
//! Every check prints a Markdown table that can be pasted into §23.6 of the architecture
//! document. Nothing is asserted here on purpose: the outcome depends on the provider's real
//! behaviour, so the printed numbers *are* the evidence and the operator compares them.
//!
//! Runs need a real endpoint (`dg-cli setup` creates one). With no key the checks cannot run
//! and the corresponding `[TBV]` rows stay open.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use dg_core::Core;
use dg_store::ModelRow;
use dg_types::{
    Block, CacheHints, CallCtx, CallTarget, ChatRequest, Concurrency, Effort, EventKind, EventSink,
    Message, ModelId, Protocol, Role, RunId, SessionId, ToolSpec, TurnId,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[derive(Args)]
pub struct ProbeArgs {
    /// Model id created by `dg-cli setup`.
    #[arg(long)]
    pub model: String,
    /// Which check to run.
    #[arg(long, default_value = "cache")]
    pub check: String,
}

pub async fn run(home: &Option<PathBuf>, set: &[String], a: ProbeArgs) -> anyhow::Result<()> {
    let core = crate::start_core(home, set).await?;
    let model = core
        .store()
        .get_model(&ModelId::new(a.model.as_str()))
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "model `{}` does not exist in this DG_HOME; run `dg-cli setup` first",
                a.model
            )
        })?;
    match a.check.as_str() {
        "cache" => probe_cache(&core, &model).await?,
        "responses" => probe_responses(&core, &model).await?,
        "effort" => probe_effort(&core, &model).await?,
        "roles" => probe_roles(&core, &model).await?,
        "thoughts" => probe_thoughts(&core, &model).await?,
        other => {
            anyhow::bail!("--check must be cache|responses|effort|roles|thoughts, got `{other}`")
        }
    }
    let _ = core.shutdown().await;
    Ok(())
}

/// §23.2 #8/#30 — prompt cache: a stable ≥ 3000-token prefix sent twice.
async fn probe_cache(core: &Core, model: &ModelRow) -> anyhow::Result<()> {
    println!(
        "## cache probe — model `{}` on `{}`",
        model.remote_id, model.endpoint_id
    );
    let system = "Stable filler paragraph for cache probing. ".repeat(900); // ≈ 3500 tokens
    let anthropic = protocol_of(core, model).await? == Some(Protocol::Anthropic);
    // Only Anthropic gets a second pass with hints off (§7.4: breakpoints are explicit there).
    let passes: &[bool] = if anthropic { &[true, false] } else { &[true] };
    println!("| round | hints | uncached | cache_read | cache_write |");
    println!("| --- | --- | --- | --- | --- |");
    for hints in passes {
        for round in 1..=2 {
            let mut req = ChatRequest::new(model.remote_id.clone());
            req.system = vec![system.clone()];
            req.messages = vec![Message::user_text("Reply with the single word: ok")];
            req.cache = CacheHints {
                breakpoints: *hints,
            };
            match call(core, model, req, None).await {
                Ok(r) => {
                    let u = r.usage.unwrap_or_default();
                    println!(
                        "| {round} | {hints} | {} | {} | {} |",
                        u.input_uncached, u.cache_read, u.cache_write
                    );
                }
                Err(e) => println!("| {round} | {hints} | ERROR | {} | {} |", e.0, e.1),
            }
        }
    }
    println!(
        "\nExpected: `cache_read > 0` on round 2 with hints on{}; a middle breakpoint is still unprobed (moving breakpoint / ~20-block lookback, §6.4).",
        if anthropic {
            ", and `cache_read == 0` with hints off"
        } else {
            ""
        }
    );
    Ok(())
}

/// §23.2 #7/#9 — `openai_responses`: stream round-trip, tool call and reasoning replay.
async fn probe_responses(core: &Core, model: &ModelRow) -> anyhow::Result<()> {
    println!(
        "## responses probe — model `{}` on `{}`",
        model.remote_id, model.endpoint_id
    );
    let tool = ToolSpec {
        name: "echo".to_owned(),
        description: "Echo a value back unchanged.".to_owned(),
        json_schema: json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"]
        }),
        concurrency: Concurrency::Serial,
        default_timeout_s: 30,
    };
    let ask = "Call the echo tool with value \"probe\".";

    let mut req = ChatRequest::new(model.remote_id.clone());
    req.system = vec!["You are a probe. Use the echo tool when asked.".to_owned()];
    req.tools = vec![tool.clone()];
    req.messages = vec![Message::user_text(ask)];
    let first = match call(core, model, req, None).await {
        Ok(r) => r,
        Err((class, msg)) => {
            println!("round 1 FAILED: {class}: {msg}");
            return Ok(());
        }
    };
    println!("### round 1");
    println!("- stop: {:?}", first.stop);
    println!("- text: {:?}", first.text);
    println!(
        "- tool_calls: {}",
        first
            .tool_calls
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("- opaques produced: {}", first.opaques.len());

    // Round 2 replays the assistant blocks (including the opaque reasoning item) plus results.
    let mut req2 = ChatRequest::new(model.remote_id.clone());
    req2.system = vec!["You are a probe. Use the echo tool when asked.".to_owned()];
    req2.tools = vec![tool];
    let mut msgs = vec![Message::user_text(ask)];
    msgs.push(Message::new(Role::Assistant, first.to_blocks()));
    let results: Vec<Block> = first
        .tool_calls
        .iter()
        .map(|c| Block::ToolResult {
            call_id: c.call_id.clone(),
            content: vec![Block::text("probe")],
            is_error: false,
        })
        .collect();
    msgs.push(if results.is_empty() {
        Message::user_text("Now answer with the single word: ok")
    } else {
        Message::new(Role::User, results)
    });
    req2.messages = msgs;
    match call(core, model, req2, None).await {
        Ok(r) => {
            let u = r.usage.unwrap_or_default();
            println!("### round 2 (replay with opaque)");
            println!("- stop: {:?}", r.stop);
            println!("- text: {:?}", r.text);
            println!(
                "- usage: uncached={} read={} write={} output={}",
                u.input_uncached, u.cache_read, u.cache_write, u.output
            );
        }
        Err((class, msg)) => println!("### round 2 (replay with opaque) FAILED: {class}: {msg}"),
    }
    Ok(())
}

/// §23.2 #11 — which `effort_levels` the provider accepts, and whether unsupported
/// parameters are learned and dropped.
async fn probe_effort(core: &Core, model: &ModelRow) -> anyhow::Result<()> {
    println!(
        "## effort probe — model `{}` on `{}`",
        model.remote_id, model.endpoint_id
    );
    let declared: Vec<String> = model
        .effort_levels_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let levels: Vec<Effort> = if declared.is_empty() {
        vec![Effort::Low, Effort::Medium, Effort::High]
    } else {
        declared
            .iter()
            .filter_map(|l| Effort::from_name(l))
            .collect()
    };
    println!("| effort | result | class | detail |");
    println!("| --- | --- | --- | --- |");
    for e in levels {
        let mut req = ChatRequest::new(model.remote_id.clone());
        req.system = vec!["Answer with one word.".to_owned()];
        req.messages = vec![Message::user_text("Say ok")];
        match call(core, model, req, Some(e)).await {
            Ok(r) => println!("| {} | accepted | - | {:?} |", e.as_str(), r.text.trim()),
            Err((class, msg)) => println!("| {} | rejected | {class} | {msg} |", e.as_str()),
        }
    }
    // `learned_drop` is persisted into the endpoint row by the executor (§7.3).
    if let Some(ep) = core.store().get_endpoint(&model.endpoint_id).await? {
        println!("\nendpoint quirks after the probe: `{}`", ep.quirks_json);
    }
    Ok(())
}

/// §23.2 #31 — consecutive same-role messages must be merged by the adapter, not rejected.
async fn probe_roles(core: &Core, model: &ModelRow) -> anyhow::Result<()> {
    println!(
        "## roles probe — model `{}` on `{}`",
        model.remote_id, model.endpoint_id
    );
    let mut req = ChatRequest::new(model.remote_id.clone());
    req.system = vec!["Answer with one word.".to_owned()];
    req.messages = vec![
        // Summary + the message that follows it (§6.5) and interrupted + next user turn (§6.6).
        Message::new(
            Role::User,
            vec![Block::summary("Summary of earlier work: nothing happened.")],
        ),
        Message::user_text("Continue."),
        Message::new(Role::Assistant, vec![Block::text("continuing")]),
        Message::new(Role::Assistant, vec![Block::text("still continuing")]),
        Message::user_text("Say ok"),
    ];
    match call(core, model, req, None).await {
        Ok(r) => println!("accepted: stop={:?} text={:?}", r.stop, r.text.trim()),
        Err((class, msg)) => println!("rejected: {class}: {msg}"),
    }
    Ok(())
}

/// §23.2 #12 — Gemini thinking token accounting, for comparison against the invoice.
async fn probe_thoughts(core: &Core, model: &ModelRow) -> anyhow::Result<()> {
    println!(
        "## thoughts probe — model `{}` on `{}`",
        model.remote_id, model.endpoint_id
    );
    if protocol_of(core, model).await? != Some(Protocol::Gemini) {
        println!(
            "note: this endpoint is not `gemini`; the counts below are the normalized RawUsage of whatever protocol it is."
        );
    }
    let mut req = ChatRequest::new(model.remote_id.clone());
    req.system = vec!["Think step by step, then answer with one word.".to_owned()];
    req.messages = vec![Message::user_text("What is 17*23?")];
    match call(core, model, req, Some(Effort::High)).await {
        Ok(r) => {
            let u = r.usage.unwrap_or_default();
            println!("| field | value |");
            println!("| --- | --- |");
            println!("| thoughtsTokenCount (reasoning) | {} |", u.reasoning);
            println!("| candidatesTokenCount (output) | {} |", u.output);
            println!("| promptTokenCount (input total) | {} |", u.input_total());
            println!("\ntext: {:?}", r.text.trim());
        }
        Err((class, msg)) => println!("FAILED: {class}: {msg}"),
    }
    Ok(())
}

/// One executor call, flattened error reporting.
async fn call(
    core: &Core,
    model: &ModelRow,
    req: ChatRequest,
    effort: Option<Effort>,
) -> Result<dg_types::ModelResponse, (String, String)> {
    let target = CallTarget::Model {
        model: model.id.clone(),
        effort,
    };
    core.model_caller()
        .call(target, req, probe_ctx())
        .await
        .map_err(|e| (e.class.as_str().to_owned(), e.message))
}

async fn protocol_of(core: &Core, model: &ModelRow) -> anyhow::Result<Option<Protocol>> {
    Ok(core
        .store()
        .get_endpoint(&model.endpoint_id)
        .await?
        .and_then(|ep| Protocol::from_name(&ep.protocol)))
}

/// A `CallCtx` detached from any session; probe traffic is logged under its own pseudo-session.
fn probe_ctx() -> CallCtx {
    CallCtx {
        session_id: SessionId::new("probe"),
        run_id: RunId::new("probe"),
        turn_id: None,
        profile: "probe".to_owned(),
        call_id: format!("pr_{}", dg_types::new_ulid()),
        cancel: CancellationToken::new(),
        timeout_s: None,
        events: Arc::new(NullSink),
        deltas: None,
        is_main: false,
    }
}

/// Discards provider events: the probe prints its own report.
struct NullSink;

impl EventSink for NullSink {
    fn emit(
        &self,
        _session_id: &SessionId,
        _run_id: Option<&RunId>,
        _turn_id: Option<&TurnId>,
        _kind: EventKind,
    ) {
    }
}
