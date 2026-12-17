//! Headless core CLI: development runs, acceptance scenarios and the phase-1 `[TBV]`
//! probe tool (§20.3, §20.4).
//!
//! `dg-cli run` drives the real `Core` — real store, real bus, real permission engine and
//! real tool registry — so a scenario exercises the same wiring the desktop UI will use.
//! Only `--mock` swaps the HTTP adapters for the scripted `MockProvider`, and that mode
//! also gets a throw-away `DG_HOME` so a scenario never writes into the user's database.

mod probe;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, CommandFactory, Parser, Subcommand};
use dg_core::settings::template;
use dg_core::trust::{self, TrustDecision};
use dg_core::{CancelScope, Core, CoreOptions, EventFilter, SessionOpts, UserInput};
use dg_providers::mock::{MockProvider, MockStep};
use dg_store::{EndpointRow, ModelRow, Project};
use dg_types::{
    Decision, EndpointId, Event, EventKind, Mode, ModelId, Origin, Protocol, Provider, SessionId,
};
use futures_util::StreamExt;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "dg-cli",
    version,
    about = "DigitalGhost headless core (dev/test)"
)]
struct Cli {
    /// Print every registered setting as a commented TOML template.
    #[arg(long)]
    dump_config: bool,
    /// Print the settings JSON Schema.
    #[arg(long)]
    dump_schema: bool,
    /// Override `DG_HOME` (config, database, logs).
    #[arg(long, global = true)]
    dg_home: Option<PathBuf>,
    /// Override one setting for this invocation.
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    set: Vec<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one prompt through the agent loop and stream events.
    Run(RunArgs),
    /// Create endpoint + key + model in one go (real providers).
    Setup(SetupArgs),
    /// Show / grant project trust (§27.7).
    Trust {
        #[arg(long)]
        project: PathBuf,
        #[arg(long)]
        all: bool,
    },
    /// Export session events as JSONL (§5.4).
    Events {
        #[arg(long)]
        session: String,
    },
    /// Live checks for phase-1 `[TBV]` items, against a real endpoint.
    Probe(probe::ProbeArgs),
}

#[derive(Args)]
struct RunArgs {
    #[arg(long)]
    project: PathBuf,
    /// Prompt text; when absent the prompt is read from stdin.
    #[arg(long)]
    prompt: Option<String>,
    /// Scenario JSON built from `MockStep` objects (implies a throw-away `DG_HOME`).
    #[arg(long)]
    mock: Option<PathBuf>,
    /// Session mode.
    #[arg(long, default_value = "safe")]
    mode: String,
    /// Model id created by `dg-cli setup`.
    #[arg(long)]
    model: Option<String>,
    /// Resolve every permission with `allow_once` instead of asking.
    #[arg(long)]
    auto_allow: bool,
    /// Answer every `ask_user` question with its first option.
    #[arg(long)]
    auto_answer: bool,
    /// Print raw event JSONL instead of the readable view.
    #[arg(long)]
    json_events: bool,
}

#[derive(Args)]
struct SetupArgs {
    /// Endpoint name.
    #[arg(long)]
    name: String,
    #[arg(long, default_value = "openai_chat")]
    protocol: String,
    /// Overrides the protocol default base URL.
    #[arg(long)]
    base_url: Option<String>,
    /// `quirks_json` of the endpoint.
    #[arg(long)]
    quirks: Option<String>,
    /// API key (stored with DPAPI, never in config).
    #[arg(long)]
    key: String,
    /// Provider-side model id, e.g. `gpt-4o-mini`.
    #[arg(long)]
    model: String,
    #[arg(long)]
    context: Option<u32>,
    #[arg(long)]
    max_output: Option<u32>,
    /// The model supports reasoning / thinking.
    #[arg(long)]
    reasoning: bool,
    #[arg(long)]
    price_in: Option<f64>,
    #[arg(long)]
    price_out: Option<f64>,
    #[arg(long)]
    price_cache_read: Option<f64>,
    #[arg(long)]
    price_cache_write: Option<f64>,
    /// Store this model as `defaults.main_model`.
    #[arg(long)]
    make_default: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.dump_config {
        print!("{}", template::dump_template());
        return Ok(());
    }
    if cli.dump_schema {
        println!("{}", template::schema_json());
        return Ok(());
    }
    let code = match cli.cmd {
        Some(Cmd::Run(a)) => run(&cli.dg_home, &cli.set, a).await?,
        Some(Cmd::Setup(a)) => {
            setup(&cli.dg_home, &cli.set, a).await?;
            0
        }
        Some(Cmd::Trust { project, all }) => {
            trust_cmd(&cli.dg_home, &cli.set, &project, all).await?;
            0
        }
        Some(Cmd::Events { session }) => {
            events_cmd(&cli.dg_home, &cli.set, &session).await?;
            0
        }
        Some(Cmd::Probe(a)) => {
            probe::run(&cli.dg_home, &cli.set, a).await?;
            0
        }
        None => {
            Cli::command().print_help()?;
            println!();
            0
        }
    };
    std::process::exit(code);
}

/// `DG_HOME`, falling back to `%USERPROFILE%\.digitalghost` (§1.1: never next to the binary).
fn default_home() -> PathBuf {
    std::env::var_os("DG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|u| PathBuf::from(u).join(".digitalghost"))
        })
        .unwrap_or_else(|| PathBuf::from(".digitalghost"))
}

/// Turns `--set key=value` into typed-looking strings for the settings registry.
fn parse_sets(sets: &[String]) -> anyhow::Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(sets.len());
    for s in sets {
        let (k, v) = s
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--set expects KEY=VALUE, got `{s}`"))?;
        let k = k.trim();
        if k.is_empty() {
            return Err(anyhow::anyhow!("--set expects KEY=VALUE, got `{s}`"));
        }
        out.push((k.to_owned(), v.trim().to_owned()));
    }
    Ok(out)
}

/// Starts the core with the real (non-mock) providers.
pub(crate) async fn start_core(home: &Option<PathBuf>, set: &[String]) -> anyhow::Result<Core> {
    let options = CoreOptions {
        dg_home: home.clone().unwrap_or_else(default_home),
        cli_overrides: parse_sets(set)?,
        ..CoreOptions::default()
    };
    Ok(Core::start(options).await?)
}

async fn run(home: &Option<PathBuf>, set: &[String], a: RunArgs) -> anyhow::Result<i32> {
    let mock_steps = match &a.mock {
        Some(p) => {
            Some(MockStep::from_json(&std::fs::read_to_string(p)?).map_err(anyhow::Error::msg)?)
        }
        None => None,
    };
    let mock = mock_steps.is_some();
    // A mock run must never touch the user's database (§20.4).
    let dg_home = home.clone().unwrap_or_else(|| {
        if mock {
            std::env::temp_dir().join(format!("dg-cli-mock-{}", dg_types::new_ulid()))
        } else {
            default_home()
        }
    });
    let core = Core::start(CoreOptions {
        dg_home,
        cli_overrides: parse_sets(set)?,
        provider_override: mock_steps
            .map(|s| Arc::new(MockProvider::new(Protocol::OpenaiChat, s)) as Arc<dyn Provider>),
        ..CoreOptions::default()
    })
    .await?;

    let project = core.open_project(&a.project, None).await?;
    let model = if mock {
        Some(
            dg_core::testing::seed_mock(&core, 9, Some((3.0, 15.0)))
                .await
                .1,
        )
    } else {
        a.model.clone().map(ModelId::new)
    };
    let mode = Mode::from_name(&a.mode).ok_or_else(|| {
        anyhow::anyhow!("--mode must be `safe` or `unrestricted`, got `{}`", a.mode)
    })?;
    let sid = core
        .create_session(
            project.id.clone(),
            SessionOpts {
                title: None,
                mode: Some(mode),
                model,
                effort: None,
            },
        )
        .await?;

    // Subscribe before sending so no event of the turn can be missed (§5.2).
    let mut stream = core.subscribe(EventFilter::session(&sid));
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let responder = core.clone();
    let (auto_allow, auto_answer, json_events) = (a.auto_allow, a.auto_answer, a.json_events);
    tokio::spawn(async move {
        let mut printer = Printer::default();
        while let Some(ev) = stream.next().await {
            if json_events {
                println!("{}", serde_json::to_string(&ev).unwrap_or_default());
            } else {
                printer.show(&ev);
            }
            match &ev.kind {
                EventKind::PermissionRequested {
                    req_id,
                    summary,
                    detail,
                    ..
                } => {
                    let allow = auto_allow
                        || ask_stdin(&format!("Allow `{summary}` ({detail})? [y/N] ")).await;
                    let decision = if allow {
                        Decision::AllowOnce
                    } else {
                        Decision::Deny
                    };
                    let _ = responder
                        .resolve_permission(req_id.clone(), decision, Origin::Ui)
                        .await;
                }
                EventKind::QuestionAsked { req_id, questions } => {
                    let answers = if auto_answer {
                        first_options(questions)
                    } else {
                        Value::Null
                    };
                    let _ = responder
                        .answer_question(req_id.clone(), answers, Origin::Ui)
                        .await;
                }
                EventKind::TurnFinished { status, .. } => {
                    let _ = done_tx.send(status.clone());
                }
                _ => {}
            }
        }
    });

    let prompt = match &a.prompt {
        Some(p) => p.clone(),
        None => read_stdin()?,
    };
    core.send_message(
        sid.clone(),
        UserInput {
            text: prompt,
            attachments: vec![],
        },
        Origin::Ui,
    )
    .await?;

    let status = tokio::select! {
        s = done_rx.recv() => s.unwrap_or_else(|| "failed".to_owned()),
        _ = tokio::signal::ctrl_c() => {
            core.cancel_turn(sid.clone(), CancelScope::All).await?;
            done_rx.recv().await.unwrap_or_else(|| "cancelled".to_owned())
        }
    };
    core.wait_idle(&sid).await?;
    let code = match status.as_str() {
        "done" => 0,
        "cancelled" => 2,
        _ => 1,
    };
    let _ = core.shutdown().await;
    Ok(code)
}

async fn setup(home: &Option<PathBuf>, set: &[String], a: SetupArgs) -> anyhow::Result<()> {
    let core = start_core(home, set).await?;
    let protocol = Protocol::from_name(&a.protocol).ok_or_else(|| {
        anyhow::anyhow!("--protocol must be openai_chat|openai_responses|anthropic|gemini")
    })?;
    let ep = core
        .store()
        .upsert_endpoint(EndpointRow {
            id: EndpointId::new(format!("ep_{}", dg_types::new_ulid())),
            name: a.name.clone(),
            protocol: protocol.as_str().to_owned(),
            base_url: a
                .base_url
                .clone()
                .unwrap_or_else(|| protocol.default_base_url().to_owned()),
            headers_json: "{}".to_owned(),
            quirks_json: a.quirks.clone().unwrap_or_else(|| "{}".to_owned()),
            enabled: true,
            created_at: dg_types::now_ms(),
        })
        .await?;
    let secret_id = format!("key_{}", dg_types::new_ulid());
    core.store()
        .put_secret(secret_id.clone(), a.key.clone())
        .await?;
    core.store()
        .insert_endpoint_key(&ep.id, "default", &secret_id)
        .await?;
    let m = core
        .store()
        .upsert_model(ModelRow {
            id: ModelId::new(format!("md_{}", dg_types::new_ulid())),
            endpoint_id: ep.id.clone(),
            remote_id: a.model.clone(),
            display_name: Some(a.model.clone()),
            context_window: a.context,
            max_output: a.max_output,
            supports_tools: true,
            supports_vision: false,
            supports_reasoning: a.reasoning,
            effort_levels_json: a.reasoning.then(|| {
                serde_json::to_string(&protocol.default_effort_levels()).unwrap_or_default()
            }),
            effort_map_json: None,
            price_in: a.price_in,
            price_out: a.price_out,
            price_cache_read: a.price_cache_read,
            price_cache_write: a.price_cache_write,
            hidden: false,
            overrides_json: "{}".to_owned(),
            fetched_at: None,
        })
        .await?;
    if a.make_default {
        core.settings()
            .set_global("defaults.main_model", json!(m.id.to_string()))
            .map_err(|e| anyhow::anyhow!("write config.toml: {e}"))?;
    }
    println!("endpoint={} model={}", ep.id, m.id);
    core.store().barrier().await?;
    let _ = core.shutdown().await;
    Ok(())
}

async fn trust_cmd(
    home: &Option<PathBuf>,
    set: &[String],
    project: &Path,
    all: bool,
) -> anyhow::Result<()> {
    let core = start_core(home, set).await?;
    let p: Project = core.open_project(project, None).await?;
    let names = core.settings().effective().list("prompt.agents_md_names");
    let candidates = trust::candidates(core.store(), &p, &names).await?;
    println!("{:<44} {:<14} STATE", "PATH", "KIND");
    for c in &candidates {
        println!("{:<44} {:<14} {:?}", c.rel_path, c.kind, c.state);
    }
    if all {
        let decisions: Vec<(String, TrustDecision)> = candidates
            .iter()
            .map(|c| (c.rel_path.clone(), TrustDecision::Trust))
            .collect();
        trust::decide(core.store(), &p, core.dg_home(), &names, &decisions, true).await?;
        if decisions.is_empty() {
            println!("no project inputs to trust");
        } else {
            println!(
                "trusted {} input(s); the project is now trusted",
                decisions.len()
            );
        }
    }
    let _ = core.shutdown().await;
    Ok(())
}

async fn events_cmd(home: &Option<PathBuf>, set: &[String], session: &str) -> anyhow::Result<()> {
    let core = start_core(home, set).await?;
    let sid = SessionId::new(session);
    let mut seq = 0u64;
    loop {
        let batch = core.events_since(sid.clone(), seq, 1000).await?;
        if batch.is_empty() {
            break;
        }
        for e in &batch {
            println!("{}", serde_json::to_string(e).unwrap_or_default());
            seq = seq.max(e.seq);
        }
    }
    let _ = core.shutdown().await;
    Ok(())
}

fn read_stdin() -> anyhow::Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

async fn ask_stdin(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let line = tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
        s
    })
    .await
    .unwrap_or_default();
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `{"<question id>": ["<first option label>"]}` — the shape `ask_user` reads back.
fn first_options(questions: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for q in questions.as_array().into_iter().flatten() {
        let id = q.get("id").and_then(Value::as_str);
        let label = q
            .get("options")
            .and_then(Value::as_array)
            .and_then(|o| o.first())
            .and_then(|o| o.get("label"))
            .and_then(Value::as_str);
        if let (Some(id), Some(label)) = (id, label) {
            out.insert(id.to_owned(), json!([label]));
        }
    }
    Value::Object(out)
}

/// Readable event view: deltas inline, tool/file lines, notices and errors on stderr.
#[derive(Default)]
struct Printer {
    open_line: bool,
    cost_usd: f64,
}

impl Printer {
    fn show(&mut self, ev: &Event) {
        match &ev.kind {
            EventKind::AssistantTextDelta { delta } => {
                print!("{delta}");
                self.open_line = true;
                let _ = std::io::stdout().flush();
            }
            EventKind::ReasoningDelta { .. } => {}
            EventKind::ToolCallRequested { tool, args, .. } => {
                self.newline();
                println!("[tool] {tool} {}", compact(args));
            }
            EventKind::ToolCallFinished {
                status,
                summary,
                duration_ms,
                ..
            } => {
                self.newline();
                println!("[tool] -> {status} {summary} ({duration_ms} ms)");
            }
            EventKind::FileChanged {
                op,
                path,
                added,
                removed,
                ..
            } => {
                self.newline();
                println!("[file] {op} {path} +{added} -{removed}");
            }
            EventKind::UsageRecorded { cost_usd, .. } => self.cost_usd = *cost_usd,
            EventKind::ContextCompacted {
                tokens_before,
                tokens_after,
                ..
            } => {
                self.newline();
                println!("[context] compacted {tokens_before} -> {tokens_after} tokens");
            }
            EventKind::Notice { level, text } => {
                self.newline();
                eprintln!("[{level}] {text}");
            }
            EventKind::Error { scope, message, .. } => {
                self.newline();
                eprintln!("[error:{scope}] {message}");
            }
            EventKind::TurnFinished {
                steps, duration_ms, ..
            } => {
                self.newline();
                println!(
                    "[done] {} · {steps} steps · ${:.4}",
                    human_ms(*duration_ms),
                    self.cost_usd
                );
            }
            _ => {}
        }
    }

    fn newline(&mut self) {
        if self.open_line {
            println!();
            self.open_line = false;
        }
    }
}

fn compact(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_default();
    if s.chars().count() > 200 {
        let head: String = s.chars().take(200).collect();
        format!("{head}...")
    } else {
        s
    }
}

fn human_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    format!("{}m {}s", secs / 60, secs % 60)
}
