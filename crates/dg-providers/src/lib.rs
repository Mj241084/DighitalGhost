//! LLM protocol adapters, model listing, usage normalization, and the
//! retry/fallback `ModelCaller` implementation (§7, §24).
//!
//! Crate boundaries (§3.2): this crate never touches `dg-tools` or `dg-agents`;
//! it speaks to storage only through `dg-store` and to everything else through the
//! traits in `dg-types` (`Provider`, `ModelCaller`, `EventSink`, `DeltaSink`).

pub mod anthropic;
pub mod circuit;
pub mod convert;
pub mod errors;
pub mod executor;
pub mod gemini;
pub mod http;
pub mod mock;
pub mod models;
pub mod openai_chat;
pub mod openai_responses;
pub mod quirks;
pub mod sse;
pub mod stream;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use dg_types::{
    BoxStream, ChatRequest, Endpoint, ModelError, Protocol, Provider, RemoteModel, StreamEvent,
};
use tokio_util::sync::CancellationToken;

pub use circuit::{CircuitRegistry, CircuitState};
pub use executor::{ModelExecutor, ProviderRegistry};
pub use http::HttpClient;
pub use stream::{Assembled, EventStream};

/// Tunable provider settings mirrored from the Settings Registry
/// (§28.5, §28.11).
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    /// `model.max_concurrent` — concurrent model calls overall.
    pub max_concurrent: usize,
    /// `model.per_endpoint` — concurrent model calls per endpoint.
    pub per_endpoint: usize,
    /// `model.main_fallback_chain` — allow a chain for the main agent.
    pub main_fallback_chain: bool,
    /// `model.main_retries` — transient-error attempts for the main agent.
    pub main_retries: u32,
    /// `model.temperature` — default sampling temperature.
    pub temperature: Option<f32>,
    /// `model.max_output_tokens` — default output cap.
    pub max_output_tokens: Option<u32>,
    /// `model.cache_hints` — send cache breakpoints (§6.4).
    pub cache_hints: bool,
    /// `chain.max_failures` — default per-step attempt budget.
    pub chain_max_failures: u32,
    /// `stream.idle_timeout_s` — allowed stream silence.
    pub stream_idle_timeout_s: u64,
    /// `stream.connect_timeout_s`.
    pub connect_timeout_s: u64,
    /// `request.timeout_main_s` — total attempt budget for the main agent.
    pub request_timeout_main_s: u64,
    /// `request.timeout_sub_s` — total attempt budget for everything else.
    pub request_timeout_sub_s: u64,
    /// `backoff.base_ms`.
    pub backoff_base_ms: u64,
    /// `backoff.cap_s`.
    pub backoff_cap_s: u64,
    /// `backoff.jitter` — ± ratio.
    pub backoff_jitter: f64,
    /// `backoff.retry_after_max_s`.
    pub retry_after_max_s: u64,
    /// `key.cooldown_429_s`.
    pub key_cooldown_429_s: u64,
    /// `key.cooldown_quota_s`.
    pub key_cooldown_quota_s: u64,
    /// `usage.cache_price_fallback`: `input` or `unpriced` (§28.5).
    pub cache_price_fallback: String,
    /// `net.proxy` — `system`, `none`, or an explicit proxy URL.
    pub net_proxy: String,
    /// `net.wait_max_min` — `waiting_network` ceiling (0 = unlimited).
    pub wait_max_min: u64,
    /// `net.circuit_failures`.
    pub circuit_failures: u32,
    /// `net.circuit_open_s`.
    pub circuit_open_s: u64,
    /// `net.probe_interval_s` lower bound.
    pub probe_min_s: u64,
    /// `net.probe_interval_s` upper bound.
    pub probe_max_s: u64,
    /// `net.tcp_keepalive_s`.
    pub tcp_keepalive_s: u64,
    /// `net.http2_keepalive_s`.
    pub http2_keepalive_s: u64,
    /// `net.pool_idle_s`.
    pub pool_idle_s: u64,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            max_concurrent: 8,
            per_endpoint: 4,
            main_fallback_chain: false,
            main_retries: 3,
            temperature: None,
            max_output_tokens: None,
            cache_hints: true,
            chain_max_failures: 3,
            stream_idle_timeout_s: quirks::DEFAULT_STREAM_IDLE_TIMEOUT_S,
            connect_timeout_s: 15,
            request_timeout_main_s: 600,
            request_timeout_sub_s: 300,
            backoff_base_ms: 500,
            backoff_cap_s: 20,
            backoff_jitter: 0.25,
            retry_after_max_s: 60,
            key_cooldown_429_s: 60,
            key_cooldown_quota_s: 3600,
            cache_price_fallback: "input".to_owned(),
            net_proxy: "system".to_owned(),
            wait_max_min: 30,
            circuit_failures: 3,
            circuit_open_s: 30,
            probe_min_s: 5,
            probe_max_s: 30,
            tcp_keepalive_s: 30,
            http2_keepalive_s: 15,
            pool_idle_s: 30,
        }
    }
}

/// HTTP-based adapter for one protocol; implements [`Provider`] (§7.2).
pub struct HttpProvider {
    protocol: Protocol,
    client: Arc<HttpClient>,
    settings: ProviderSettings,
}

impl HttpProvider {
    /// Creates an adapter for `protocol`.
    #[must_use]
    pub fn new(protocol: Protocol, client: Arc<HttpClient>, settings: ProviderSettings) -> Self {
        Self {
            protocol,
            client,
            settings,
        }
    }
}

#[async_trait]
impl Provider for HttpProvider {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    async fn list_models(&self, ep: &Endpoint, key: &str) -> Result<Vec<RemoteModel>, ModelError> {
        models::list_models(&self.client, &self.settings, ep, key).await
    }

    async fn stream(
        &self,
        ep: &Endpoint,
        key: &str,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<StreamEvent>, ModelError> {
        stream::open_stream(&self.client, &self.settings, ep, key, req, cancel).await
    }
}

/// Convenience: builds one `HttpProvider` per protocol.
#[must_use]
pub fn standard_protocols(
    client: Arc<HttpClient>,
    settings: &ProviderSettings,
) -> HashMap<Protocol, Arc<dyn Provider>> {
    let mut providers: HashMap<Protocol, Arc<dyn Provider>> = HashMap::new();
    for protocol in [
        Protocol::OpenaiChat,
        Protocol::OpenaiResponses,
        Protocol::Anthropic,
        Protocol::Gemini,
    ] {
        providers.insert(
            protocol,
            Arc::new(HttpProvider::new(
                protocol,
                Arc::clone(&client),
                settings.clone(),
            )),
        );
    }
    providers
}
