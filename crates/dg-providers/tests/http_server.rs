//! Transport-level tests against a real local HTTP server (§24.7).
//!
//! The server is a plain `tokio::net::TcpListener` speaking HTTP/1.1, which is
//! enough to inject 429s, silence and connection failures without pulling a web
//! framework into the dependency graph (§20.4).

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    TestEnv, TestSink, add_endpoint, add_endpoint_with_quirks, add_key, add_model, call_ctx,
    fast_settings, set_single_step_chain,
};
use dg_providers::ModelExecutor;
use dg_store::ChainStep;
use dg_types::{CallTarget, ChatRequest, ErrorClass, ModelCaller, Protocol};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// One scripted HTTP response.
#[derive(Clone)]
enum Reply {
    /// Complete response with a body.
    Body {
        status: u16,
        content_type: &'static str,
        body: String,
        extra_headers: Vec<(&'static str, &'static str)>,
    },
    /// Headers first, then silence (stream never produces data).
    Silent,
}

impl Reply {
    fn sse(body: &str) -> Self {
        Self::Body {
            status: 200,
            content_type: "text/event-stream",
            body: body.to_owned(),
            extra_headers: Vec::new(),
        }
    }
}

struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl TestServer {
    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests poisoned").len()
    }

    fn last_request(&self) -> String {
        self.requests
            .lock()
            .expect("requests poisoned")
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

/// Starts a server answering `replies` in order, repeating the last one.
async fn spawn_server(replies: Vec<Reply>) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::new(AtomicUsize::new(0));
    let collected = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let collected = Arc::clone(&collected);
            let counter = Arc::clone(&counter);
            let replies = replies.clone();
            tokio::spawn(async move {
                // Read the request head plus declared body. A bare TCP probe (used by
                // the §24.2 connection check) sends nothing and is never scripted.
                let mut buffer = vec![0u8; 16 * 1024];
                let mut text = String::new();
                let mut content_length = 0usize;
                let mut headers_done = false;
                loop {
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    if !headers_done && let Some(pos) = text.find("\r\n\r\n") {
                        headers_done = true;
                        content_length = text
                            .lines()
                            .find_map(|line| {
                                let lower = line.to_lowercase();
                                lower
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if text.len() >= pos + 4 + content_length {
                            break;
                        }
                    } else if headers_done
                        && let Some(pos) = text.find("\r\n\r\n")
                        && text.len() >= pos + 4 + content_length
                    {
                        break;
                    }
                }
                if text.is_empty() {
                    return;
                }
                collected.lock().expect("requests poisoned").push(text);
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let reply = replies
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| replies.last().cloned().expect("at least one reply"));
                match reply {
                    Reply::Body {
                        status,
                        content_type,
                        body,
                        extra_headers,
                    } => {
                        let mut head = format!(
                            "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n",
                            if status == 200 { "OK" } else { "Error" },
                            body.len()
                        );
                        for (name, value) in extra_headers {
                            head.push_str(&format!("{name}: {value}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(body.as_bytes()).await;
                        let _ = socket.flush().await;
                    }
                    Reply::Silent => {
                        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.flush().await;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
            });
        }
    });
    TestServer { addr, requests }
}

fn openai_body() -> String {
    concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"live over http\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n",
    )
    .to_owned()
}

#[tokio::test]
async fn http_429_with_retry_after_is_retried_and_then_streams() {
    let server = spawn_server(vec![
        Reply::Body {
            status: 429,
            content_type: "application/json",
            body: "{\"error\":{\"message\":\"rate limited\"}}".to_owned(),
            extra_headers: vec![("retry-after", "0")],
        },
        Reply::sse(&openai_body()),
    ])
    .await;

    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "live", Protocol::OpenaiChat, &server.base_url()).await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", Some(1.0), Some(2.0)).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let executor = ModelExecutor::new(env.store.clone(), fast_settings()).expect("executor");
    let sink = Arc::new(TestSink::default());
    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            ChatRequest::new("x"),
            call_ctx(&env, Arc::clone(&sink), CancellationToken::new()),
        )
        .await
        .expect("second request succeeds");

    assert_eq!(response.text, "live over http");
    assert_eq!(server.request_count(), 2);
    // The retried request must carry the fresh auth header and the stream flag.
    let request = server.last_request();
    assert!(
        request
            .to_lowercase()
            .contains("authorization: bearer sk-primary")
    );
    assert!(request.contains("\"stream\":true"));
    assert_eq!(response.usage.map(|usage| usage.input_uncached), Some(10));
}

#[tokio::test]
async fn unreachable_endpoint_falls_back_without_touching_the_key() {
    let server = spawn_server(vec![Reply::sse(&openai_body())]).await;

    let env = TestEnv::new().await;
    // Port 9 is closed: the transport reports a network failure.
    let dead = add_endpoint(&env, "dead", Protocol::OpenaiChat, "http://127.0.0.1:9/v1").await;
    let live = add_endpoint(&env, "live", Protocol::OpenaiChat, &server.base_url()).await;
    let dead_key = add_key(&env, &dead, "dead-key").await;
    add_key(&env, &live, "live-key").await;
    let dead_model = add_model(&env, &dead, "dead-model", None, None).await;
    let live_model = add_model(&env, &live, "live-model", None, None).await;
    env.store
        .set_chain(
            "general",
            vec![
                ChainStep {
                    profile: "general".to_owned(),
                    position: 0,
                    model_id: dead_model,
                    effort: None,
                    key_ids_json: None,
                    max_failures: 1,
                    timeout_s: None,
                    params_json: "{}".to_owned(),
                },
                ChainStep {
                    profile: "general".to_owned(),
                    position: 1,
                    model_id: live_model.clone(),
                    effort: None,
                    key_ids_json: None,
                    max_failures: 1,
                    timeout_s: None,
                    params_json: "{}".to_owned(),
                },
            ],
        )
        .await
        .expect("chain");

    let mut settings = fast_settings();
    settings.net_proxy = "none".to_owned();
    settings.circuit_failures = 1;
    let executor = ModelExecutor::new(env.store.clone(), settings).expect("executor");
    let sink = Arc::new(TestSink::default());
    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            ChatRequest::new("x"),
            call_ctx(&env, Arc::clone(&sink), CancellationToken::new()),
        )
        .await
        .expect("healthy endpoint serves the call");

    assert_eq!(response.model_id.as_ref(), Some(&live_model));
    // §24.2: a network failure is not the key's fault.
    let keys = env.store.list_endpoint_keys(&dead).await.expect("keys");
    let key = keys
        .iter()
        .find(|key| key.id == dead_key)
        .expect("dead key row");
    assert_eq!(key.status, "ok");
    assert!(executor.endpoint_offline(dead.as_str()));
}

#[tokio::test]
async fn silent_stream_times_out_after_the_idle_budget() {
    let server = spawn_server(vec![Reply::Silent]).await;

    let env = TestEnv::new().await;
    let quirks = serde_json::json!({"stream_idle_timeout_s": 1}).to_string();
    let endpoint = add_endpoint_with_quirks(
        &env,
        "silent",
        Protocol::OpenaiChat,
        &server.base_url(),
        &quirks,
    )
    .await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let mut settings = fast_settings();
    settings.net_proxy = "none".to_owned();
    settings.request_timeout_sub_s = 20;
    let executor = ModelExecutor::new(env.store.clone(), settings).expect("executor");
    let sink = Arc::new(TestSink::default());
    let error = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            ChatRequest::new("x"),
            call_ctx(&env, Arc::clone(&sink), CancellationToken::new()),
        )
        .await
        .expect_err("silent stream fails");

    // The probe to the listening server succeeds, so this is a provider-side
    // timeout (§24.2) and the attempt is retried exactly once.
    assert_eq!(error.class, ErrorClass::Timeout);
    assert_eq!(
        server.request_count(),
        2,
        "one retry after the provider timeout"
    );
    assert!(error.message.contains("silent"));
}
