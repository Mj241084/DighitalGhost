//! `ModelCaller` implementation: chain resolution, key selection, retry/backoff,
//! fallback, circuit breaker, `waiting_network` and usage recording
//! (§7.6, §24.2, §24.3).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dg_store::{ChainStep, EndpointKey, ModelRow, NewUsageRow, Store, model_prices};
use dg_types::{
    CallCtx, CallTarget, ChatRequest, Effort, Endpoint, ErrorClass, EventKind, ModelCaller,
    ModelError, ModelResponse, Opaque, Prices, Protocol, Provider, RawUsage, compute_cost, now_ms,
};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::circuit::{CircuitRegistry, CircuitState};
use crate::http::{self, HttpClient};
use crate::stream::{self, Assembled};
use crate::{ProviderSettings, convert, quirks};

/// Protocol → adapter map. Tests can inject a scripted adapter per protocol
/// (§20.4 "mock provider").
pub struct ProviderRegistry {
    providers: HashMap<Protocol, Arc<dyn Provider>>,
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRegistry")
            .field("protocols", &self.providers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ProviderRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            providers: HashMap::new(),
        }
    }

    /// Registry with the HTTP adapter for every supported protocol.
    #[must_use]
    pub fn standard(client: Arc<HttpClient>, settings: &ProviderSettings) -> Self {
        Self {
            providers: crate::standard_protocols(client, settings),
        }
    }

    /// Registers (or replaces) the adapter of a protocol.
    pub fn insert(&mut self, provider: Arc<dyn Provider>) {
        self.providers.insert(provider.protocol(), provider);
    }

    /// Adapter for a protocol.
    #[must_use]
    pub fn get(&self, protocol: Protocol) -> Option<Arc<dyn Provider>> {
        self.providers.get(&protocol).cloned()
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Outcome of key selection for one attempt (§7.6).
enum KeySelection {
    /// A usable key plus its decrypted secret.
    Found(EndpointKey, String),
    /// No key can be used right now; the step should be skipped.
    Unavailable { class: ErrorClass, reason: String },
}

/// One resolved fallback step (§7.6).
#[derive(Debug, Clone)]
struct Step {
    model: ModelRow,
    endpoint: Endpoint,
    effort: Option<Effort>,
    key_ids: Option<Vec<String>>,
    max_failures: u32,
    timeout_s: u64,
    extra: Value,
    prices: Prices,
}

impl Step {
    fn circuit_key(&self) -> String {
        self.endpoint.id.to_string()
    }
}

/// Usage row inputs, grouped to keep the signature readable.
struct UsageInput<'a> {
    step: &'a Step,
    key_id: Option<&'a str>,
    ctx: &'a CallCtx,
    usage: RawUsage,
    latency_ms: u64,
    ok: bool,
    error_class: Option<ErrorClass>,
    attempt: u32,
    estimated: bool,
}

/// Default [`ModelCaller`]: retry, fallback, key health, circuits and usage (§7.6).
pub struct ModelExecutor {
    store: Store,
    registry: ProviderRegistry,
    settings: ProviderSettings,
    circuits: CircuitRegistry,
    global: Arc<Semaphore>,
    endpoint_sems: Mutex<HashMap<String, Arc<Semaphore>>>,
    cursors: Mutex<HashMap<String, usize>>,
}

impl std::fmt::Debug for ModelExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelExecutor")
            .field("settings", &self.settings)
            .finish()
    }
}

impl ModelExecutor {
    /// Builds the default executor (HTTP adapters for all protocols).
    pub fn new(store: Store, settings: ProviderSettings) -> Result<Self, ModelError> {
        let client = Arc::new(HttpClient::new(&settings)?);
        let registry = ProviderRegistry::standard(Arc::clone(&client), &settings);
        Ok(Self::with_registry(store, settings, registry))
    }

    /// Builds an executor around an explicit registry (tests, scripted adapters).
    #[must_use]
    pub fn with_registry(
        store: Store,
        settings: ProviderSettings,
        registry: ProviderRegistry,
    ) -> Self {
        let global = Arc::new(Semaphore::new(settings.max_concurrent.max(1)));
        Self {
            store,
            registry,
            circuits: CircuitRegistry::new(settings.circuit_failures, settings.circuit_open_s),
            settings,
            global,
            endpoint_sems: Mutex::new(HashMap::new()),
            cursors: Mutex::new(HashMap::new()),
        }
    }

    /// Effective provider settings.
    #[must_use]
    pub fn settings(&self) -> &ProviderSettings {
        &self.settings
    }

    /// True when the endpoint is currently tripped (§24.2).
    #[must_use]
    pub fn endpoint_offline(&self, endpoint_id: &str) -> bool {
        self.circuits.is_open(endpoint_id, now_ms())
    }

    /// Lists remote models of an endpoint with the endpoint's own protocol (§7.3).
    pub async fn list_models(
        &self,
        endpoint: &Endpoint,
        key: &str,
    ) -> Result<Vec<dg_types::RemoteModel>, ModelError> {
        let provider = self
            .registry
            .get(endpoint.protocol)
            .ok_or_else(|| self.no_adapter(endpoint.protocol))?;
        provider.list_models(endpoint, key).await
    }

    fn no_adapter(&self, protocol: Protocol) -> ModelError {
        ModelError::new(
            ErrorClass::BadRequest,
            format!("no adapter registered for protocol `{}`", protocol.as_str()),
        )
    }

    // ------------------------------------------------------------------
    // Chain resolution
    // ------------------------------------------------------------------

    async fn resolve_steps(
        &self,
        target: &CallTarget,
        req: &ChatRequest,
    ) -> Result<Vec<Step>, ModelError> {
        match target {
            CallTarget::Model { model, effort } => {
                let row = self.model_row(model.as_str()).await?;
                let effort = effort.or(req.effort);
                let mut steps = vec![
                    self.build_step(
                        row,
                        effort,
                        None,
                        self.settings.main_retries,
                        self.settings.request_timeout_main_s,
                        "",
                    )
                    .await?,
                ];
                if self.settings.main_fallback_chain {
                    steps.extend(self.chain_steps("main").await?);
                }
                Ok(steps)
            }
            CallTarget::Profile(profile) => {
                let steps = self.chain_steps(profile).await?;
                if steps.is_empty() {
                    return Err(ModelError::new(
                        ErrorClass::Unknown,
                        format!("profile `{profile}` has an empty chain"),
                    ));
                }
                Ok(steps)
            }
        }
    }

    async fn chain_steps(&self, profile: &str) -> Result<Vec<Step>, ModelError> {
        let chain: Vec<ChainStep> = self.store.get_chain(profile).await.map_err(storage_error)?;
        let mut steps = Vec::new();
        for step in chain {
            let row = self.model_row(step.model_id.as_str()).await?;
            let effort = step
                .effort
                .as_deref()
                .and_then(Effort::from_name)
                .or(Some(Effort::Default));
            let key_ids = step
                .key_ids_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
                .filter(|ids| !ids.is_empty());
            let max_failures = if step.max_failures == 0 {
                self.settings.chain_max_failures
            } else {
                step.max_failures
            };
            let timeout_s = step
                .timeout_s
                .map_or(self.settings.request_timeout_sub_s, u64::from);
            steps.push(
                self.build_step(
                    row,
                    effort,
                    key_ids,
                    max_failures,
                    timeout_s,
                    &step.params_json,
                )
                .await?,
            );
        }
        Ok(steps)
    }

    async fn model_row(&self, model_id: &str) -> Result<ModelRow, ModelError> {
        self.store
            .get_model(&dg_types::ModelId::new(model_id))
            .await
            .map_err(storage_error)?
            .ok_or_else(|| {
                ModelError::new(
                    ErrorClass::BadRequest,
                    format!("model `{model_id}` no longer exists; pick another model"),
                )
            })
    }

    async fn build_step(
        &self,
        model: ModelRow,
        effort: Option<Effort>,
        key_ids: Option<Vec<String>>,
        max_failures: u32,
        timeout_s: u64,
        params_json: &str,
    ) -> Result<Step, ModelError> {
        let endpoint_row = self
            .store
            .get_endpoint(&model.endpoint_id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| {
                ModelError::new(
                    ErrorClass::BadRequest,
                    format!("endpoint of model `{}` no longer exists", model.remote_id),
                )
            })?;
        let endpoint = quirks::endpoint_from_row(&endpoint_row)?;
        if !endpoint.enabled {
            return Err(ModelError::new(
                ErrorClass::BadRequest,
                format!("endpoint `{}` is disabled in settings", endpoint.name),
            ));
        }

        // Final merge-patch: extra_body → step params → effort patch (§7.2).
        let mut extra = endpoint
            .quirks
            .extra_body
            .clone()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        if !params_json.trim().is_empty()
            && let Ok(params) = serde_json::from_str::<Value>(params_json)
        {
            convert::merge_patch(&mut extra, &params);
        }
        let effort_map = model
            .effort_map_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<Value>(json).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| endpoint.protocol.default_effort_map());
        if let Some(patch) = effort.and_then(|e| quirks::effort_patch(&effort_map, e)) {
            convert::merge_patch(&mut extra, &patch);
        }

        Ok(Step {
            prices: model_prices(&model),
            model,
            endpoint,
            effort,
            key_ids,
            max_failures: max_failures.max(1),
            timeout_s: timeout_s.max(1),
            extra,
        })
    }

    // ------------------------------------------------------------------
    // Step execution
    // ------------------------------------------------------------------

    async fn run_step(
        &self,
        step: &Step,
        chain: &[Step],
        req: &ChatRequest,
        ctx: &CallCtx,
    ) -> Result<ModelResponse, ModelError> {
        let circuit_key = step.circuit_key();
        if self.circuits.is_open(&circuit_key, now_ms()) {
            if http::tcp_probe(&step.endpoint.base_url).await {
                self.circuits.record_success(&circuit_key);
            } else if self.all_chain_open(chain) {
                self.await_network(step, ctx).await?;
            } else {
                return Err(ModelError::new(
                    ErrorClass::Network,
                    format!(
                        "endpoint `{}` is unreachable (circuit open)",
                        step.endpoint.name
                    ),
                ));
            }
        }

        let mut attempt: u32 = 1;
        let mut drop_retried = false;
        let mut timeout_retried = false;
        loop {
            if attempt > step.max_failures {
                return Err(ModelError::new(
                    ErrorClass::Overloaded,
                    format!(
                        "`{}` failed {attempt} times on `{}`; try again or switch model",
                        step.model.remote_id, step.endpoint.name
                    ),
                ));
            }
            let (key, secret) = match self.pick_key(step).await? {
                KeySelection::Found(key, secret) => (key, secret),
                KeySelection::Unavailable { class, reason } => {
                    return Err(ModelError::new(class, reason));
                }
            };
            self.emit(
                ctx,
                EventKind::ModelCallStarted {
                    call_id: ctx.call_id.clone(),
                    profile: ctx.profile.clone(),
                    endpoint: step.endpoint.name.clone(),
                    model: step.model.remote_id.clone(),
                    attempt,
                },
            );
            let started = Instant::now();
            let outcome = self.attempt(step, &secret, req, ctx).await;
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

            match outcome {
                Ok(assembled) => {
                    let estimated = assembled.usage.is_none();
                    let usage = assembled
                        .usage
                        .unwrap_or_else(|| estimate_usage(req, &assembled));
                    let usage_id = self
                        .record_usage(UsageInput {
                            step,
                            key_id: Some(key.id.as_str()),
                            ctx,
                            usage,
                            latency_ms,
                            ok: true,
                            error_class: None,
                            attempt,
                            estimated,
                        })
                        .await?;
                    self.emit(
                        ctx,
                        EventKind::ModelCallFinished {
                            call_id: ctx.call_id.clone(),
                            usage_id,
                            ok: true,
                            error_class: None,
                            latency_ms,
                        },
                    );
                    self.emit_usage_recorded(ctx, usage_id).await;
                    self.circuits.record_success(&circuit_key);
                    return Ok(ModelResponse {
                        text: assembled.text,
                        reasoning: assembled.reasoning,
                        opaques: retarget_opaques(assembled.opaques, &step.model.id),
                        tool_calls: assembled.tool_calls,
                        usage: Some(usage),
                        stop: assembled.stop,
                        latency_ms,
                        usage_id,
                        model_id: Some(step.model.id.clone()),
                        endpoint_id: Some(step.endpoint.id.clone()),
                        key_id: Some(key.id.to_string()),
                    });
                }
                Err(err) => {
                    let usage_id = self
                        .record_usage(UsageInput {
                            step,
                            key_id: Some(key.id.as_str()),
                            ctx,
                            usage: RawUsage::default(),
                            latency_ms,
                            ok: false,
                            error_class: Some(err.class),
                            attempt,
                            estimated: false,
                        })
                        .await?;
                    self.emit(
                        ctx,
                        EventKind::ModelCallFinished {
                            call_id: ctx.call_id.clone(),
                            usage_id,
                            ok: false,
                            error_class: Some(err.class.as_str().to_owned()),
                            latency_ms,
                        },
                    );
                    match err.class {
                        ErrorClass::Cancelled => return Err(err),
                        ErrorClass::ContextLength | ErrorClass::ContentFilter => return Err(err),
                        ErrorClass::Auth => {
                            self.set_key_status(&key, "invalid", None, Some(err.message.clone()))
                                .await;
                            attempt += 1;
                        }
                        ErrorClass::RateLimit => {
                            let cooldown = err
                                .retry_after_s
                                .unwrap_or(self.settings.key_cooldown_429_s);
                            self.set_key_status(
                                &key,
                                "cooldown",
                                Some(now_ms().saturating_add(secs_to_ms(cooldown))),
                                Some(err.message.clone()),
                            )
                            .await;
                            self.sleep_backoff(attempt).await;
                            attempt += 1;
                        }
                        ErrorClass::Quota => {
                            self.set_key_status(
                                &key,
                                "cooldown",
                                Some(now_ms().saturating_add(secs_to_ms(
                                    self.settings.key_cooldown_quota_s,
                                ))),
                                Some(err.message.clone()),
                            )
                            .await;
                            attempt += 1;
                        }
                        ErrorClass::Overloaded => {
                            self.sleep_backoff(attempt).await;
                            attempt += 1;
                        }
                        ErrorClass::Unknown => {
                            if attempt == 1 {
                                self.sleep_backoff(attempt).await;
                                attempt += 1;
                            } else {
                                return Err(err);
                            }
                        }
                        ErrorClass::BadRequest => {
                            if let Some(param) = err.rejected_param.clone() {
                                self.learn_drop(step, &param).await;
                                if !drop_retried {
                                    drop_retried = true;
                                    continue;
                                }
                            }
                            return Err(err);
                        }
                        ErrorClass::Timeout => {
                            // §24.2: stream silence is ambiguous — a probe decides
                            // between a provider-side timeout and a network failure.
                            if http::tcp_probe(&step.endpoint.base_url).await {
                                if !timeout_retried {
                                    timeout_retried = true;
                                    attempt += 1;
                                    continue;
                                }
                                return Err(err);
                            }
                            if self
                                .handle_network_error(&circuit_key, chain, step, ctx)
                                .await?
                            {
                                // All endpoints are offline: waited out `waiting_network`.
                                continue;
                            }
                            return Err(ModelError::new(ErrorClass::Network, err.message));
                        }
                        ErrorClass::Network => {
                            if self
                                .handle_network_error(&circuit_key, chain, step, ctx)
                                .await?
                            {
                                continue;
                            }
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    /// Applies the §24.2/§24.3 network rules.
    ///
    /// Returns `Ok(true)` when the caller should retry the same step (either the
    /// circuit has not tripped yet or `waiting_network` completed), `Ok(false)` when
    /// another chain step should be tried.
    async fn handle_network_error(
        &self,
        circuit_key: &str,
        chain: &[Step],
        step: &Step,
        ctx: &CallCtx,
    ) -> Result<bool, ModelError> {
        let state = self.circuits.record_failure(circuit_key, now_ms());
        if state != CircuitState::Open {
            // Network errors never consume the step's attempt budget (§24.2).
            self.sleep_backoff(1).await;
            return Ok(true);
        }
        if self.all_chain_open(chain) {
            self.await_network(step, ctx).await?;
            return Ok(true);
        }
        Ok(false)
    }

    fn all_chain_open(&self, chain: &[Step]) -> bool {
        let keys: Vec<String> = chain.iter().map(Step::circuit_key).collect();
        self.circuits.all_open(&keys, now_ms())
    }

    async fn await_network(&self, step: &Step, ctx: &CallCtx) -> Result<(), ModelError> {
        let deadline = if self.settings.wait_max_min == 0 {
            None
        } else {
            Some(
                Instant::now() + Duration::from_secs(self.settings.wait_max_min.saturating_mul(60)),
            )
        };
        self.emit(
            ctx,
            EventKind::NetworkState {
                scope: "endpoint".to_owned(),
                id: step.endpoint.name.clone(),
                state: "open".to_owned(),
                since: now_ms(),
            },
        );
        let mut interval = self.settings.probe_min_s.max(1);
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if ctx.cancel.is_cancelled() {
                return Err(ModelError::new(
                    ErrorClass::Cancelled,
                    "cancelled while waiting for network",
                ));
            }
            if http::tcp_probe(&step.endpoint.base_url).await {
                self.circuits.record_success(&step.circuit_key());
                self.emit(
                    ctx,
                    EventKind::NetworkState {
                        scope: "endpoint".to_owned(),
                        id: step.endpoint.name.clone(),
                        state: "closed".to_owned(),
                        since: now_ms(),
                    },
                );
                return Ok(());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(ModelError::new(
                    ErrorClass::Network,
                    format!(
                        "still offline after {} minutes; retry when the connection is back",
                        self.settings.wait_max_min
                    ),
                ));
            }
            interval = interval
                .saturating_mul(2)
                .min(self.settings.probe_max_s.max(interval));
        }
    }

    async fn attempt(
        &self,
        step: &Step,
        key: &str,
        req: &ChatRequest,
        ctx: &CallCtx,
    ) -> Result<Assembled, ModelError> {
        let provider = self
            .registry
            .get(step.endpoint.protocol)
            .ok_or_else(|| self.no_adapter(step.endpoint.protocol))?;

        let _global = Arc::clone(&self.global)
            .acquire_owned()
            .await
            .map_err(|_| ModelError::new(ErrorClass::Unknown, "model semaphore closed"))?;
        let endpoint_sem = self.endpoint_semaphore(&step.circuit_key());
        let _endpoint = endpoint_sem
            .acquire_owned()
            .await
            .map_err(|_| ModelError::new(ErrorClass::Unknown, "endpoint semaphore closed"))?;

        let mut per_request = req.clone();
        per_request.model = step.model.remote_id.clone();
        per_request.effort = step.effort;
        per_request.extra = step.extra.clone();
        per_request.max_output = req
            .max_output
            .or(step.model.max_output)
            .or(self.settings.max_output_tokens);
        if per_request.temperature.is_none() {
            per_request.temperature = self.settings.temperature;
        }
        per_request.cache.breakpoints = req.cache.breakpoints && self.settings.cache_hints;

        let events = provider
            .stream(&step.endpoint, key, per_request, ctx.cancel.clone())
            .await?;
        let collected = stream::collect(events, ctx.deltas.clone(), &ctx.call_id);
        let budget = Duration::from_secs(step.timeout_s);
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(ModelError::new(ErrorClass::Cancelled, "cancelled")),
            result = tokio::time::timeout(budget, collected) => match result {
                Err(_) => Err(ModelError::new(
                    ErrorClass::Timeout,
                    format!("attempt exceeded {}s", step.timeout_s),
                )),
                Ok(inner) => inner,
            },
        }
    }

    fn endpoint_semaphore(&self, key: &str) -> Arc<Semaphore> {
        let mut map = self
            .endpoint_sems
            .lock()
            .expect("endpoint semaphore map poisoned");
        Arc::clone(
            map.entry(key.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(self.settings.per_endpoint.max(1)))),
        )
    }

    // ------------------------------------------------------------------
    // Keys
    // ------------------------------------------------------------------

    /// Picks the next usable key and decrypts its secret (§7.6).
    async fn pick_key(&self, step: &Step) -> Result<KeySelection, ModelError> {
        let now = now_ms();
        let keys = self
            .store
            .list_endpoint_keys(&step.endpoint.id)
            .await
            .map_err(storage_error)?;
        if keys.is_empty() {
            return Ok(KeySelection::Unavailable {
                class: ErrorClass::Auth,
                reason: format!(
                    "endpoint `{}` has no API key configured; add one in settings",
                    step.endpoint.name
                ),
            });
        }

        let mut healthy = Vec::new();
        let mut cooling = false;
        let mut invalid = false;
        for key in keys {
            if !key.enabled {
                continue;
            }
            if key.status == "invalid" {
                invalid = true;
                continue;
            }
            if key.status == "cooldown" {
                match key.cooldown_until {
                    Some(until) if until > now => {
                        cooling = true;
                        continue;
                    }
                    // Cooldown elapsed: the key is usable again (§7.6).
                    _ => {
                        self.store
                            .update_key_status(&key.id, "ok", None, None)
                            .await
                            .map_err(storage_error)?;
                    }
                }
            }
            healthy.push(key);
        }
        if healthy.is_empty() {
            return Ok(if invalid {
                KeySelection::Unavailable {
                    class: ErrorClass::Auth,
                    reason: format!(
                        "every API key of endpoint `{}` is invalid; replace or add a key",
                        step.endpoint.name
                    ),
                }
            } else {
                KeySelection::Unavailable {
                    class: ErrorClass::RateLimit,
                    reason: if cooling {
                        format!(
                            "every API key of endpoint `{}` is cooling down after a rate limit",
                            step.endpoint.name
                        )
                    } else {
                        format!("no enabled API key for endpoint `{}`", step.endpoint.name)
                    },
                }
            });
        }

        let chosen = match &step.key_ids {
            Some(ids) if !ids.is_empty() => healthy
                .into_iter()
                .find(|key| ids.iter().any(|id| id == key.id.as_str())),
            _ => {
                let mut cursors = self.cursors.lock().expect("key cursor map poisoned");
                let cursor = cursors.entry(step.circuit_key()).or_insert(0);
                let index = *cursor % healthy.len();
                *cursor = cursor.wrapping_add(1);
                Some(healthy.swap_remove(index))
            }
        };
        let Some(key) = chosen else {
            return Ok(KeySelection::Unavailable {
                class: ErrorClass::Auth,
                reason: format!(
                    "none of the keys configured for endpoint `{}` are in this chain step",
                    step.endpoint.name
                ),
            });
        };
        let secret = self
            .store
            .get_secret(key.secret_id.clone())
            .await
            .map_err(storage_error)?;
        Ok(KeySelection::Found(key, secret.to_string()))
    }

    async fn set_key_status(
        &self,
        key: &EndpointKey,
        status: &str,
        cooldown_until: Option<i64>,
        last_error: Option<String>,
    ) {
        // Key health is bookkeeping: a failure here must not mask the model error.
        let _ = self
            .store
            .update_key_status(&key.id, status, cooldown_until, last_error)
            .await;
    }

    /// Remembers a parameter the provider rejected (§7.1 `learned_drop`).
    async fn learn_drop(&self, step: &Step, param: &str) {
        let Ok(Some(row)) = self.store.get_endpoint(&step.endpoint.id).await else {
            return;
        };
        let mut quirks = quirks::parse_quirks(&row.quirks_json);
        if quirks.learned_drop.iter().any(|name| name == param) {
            return;
        }
        quirks.learned_drop.push(param.to_owned());
        let Ok(quirks_json) = serde_json::to_string(&quirks) else {
            return;
        };
        let updated = dg_store::EndpointRow { quirks_json, ..row };
        let _ = self.store.upsert_endpoint(updated).await;
    }

    // ------------------------------------------------------------------
    // Usage and events
    // ------------------------------------------------------------------

    async fn record_usage(&self, input: UsageInput<'_>) -> Result<Option<i64>, ModelError> {
        let cost = compute_cost(&input.usage, &input.step.prices);
        let cost_usd =
            if self.settings.cache_price_fallback == "unpriced" && cost.cache_price_fallback {
                None
            } else {
                cost.cost_usd
            };
        let row = NewUsageRow {
            session_id: input.ctx.session_id.to_string(),
            run_id: input.ctx.run_id.to_string(),
            profile: input.ctx.profile.clone(),
            ts: now_ms(),
            endpoint_id: Some(input.step.endpoint.id.to_string()),
            model_id: Some(input.step.model.id.to_string()),
            key_id: input.key_id.map(ToOwned::to_owned),
            usage: input.usage,
            cost_usd,
            latency_ms: Some(input.latency_ms),
            ok: input.ok,
            error_class: input.error_class.map(|class| class.as_str().to_owned()),
            attempt: input.attempt,
            estimated: input.estimated,
        };
        self.store
            .insert_usage(row)
            .await
            .map(Some)
            .map_err(storage_error)
    }

    async fn emit_usage_recorded(&self, ctx: &CallCtx, usage_id: Option<i64>) {
        let Ok(totals) = self.store.usage_totals(ctx.session_id.as_str()).await else {
            return;
        };
        self.emit(
            ctx,
            EventKind::UsageRecorded {
                usage_id: usage_id.unwrap_or(0),
                calls: totals.calls,
                input_tokens: totals.input_total(),
                output_tokens: totals.output,
                cost_usd: totals.cost_usd,
                unpriced_calls: totals.unpriced_calls,
            },
        );
    }

    fn emit(&self, ctx: &CallCtx, kind: EventKind) {
        ctx.events.emit(
            &ctx.session_id,
            Some(&ctx.run_id),
            ctx.turn_id.as_ref(),
            kind,
        );
    }

    async fn sleep_backoff(&self, attempt: u32) {
        let exponent = attempt.saturating_sub(1).min(16);
        let base_ms = self
            .settings
            .backoff_base_ms
            .saturating_mul(1u64 << exponent);
        let capped_ms = base_ms.min(self.settings.backoff_cap_s.saturating_mul(1000));
        let jitter = self.settings.backoff_jitter.clamp(0.0, 0.9);
        let factor = 1.0 + (pseudo_random_unit() * 2.0 - 1.0) * jitter;
        let ms = (capped_ms as f64 * factor).max(1.0) as u64;
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

#[async_trait]
impl ModelCaller for ModelExecutor {
    async fn call(
        &self,
        target: CallTarget,
        req: ChatRequest,
        ctx: CallCtx,
    ) -> Result<ModelResponse, ModelError> {
        let steps = self.resolve_steps(&target, &req).await?;
        let step_count = steps.len();
        // The first non-terminal failure is the root cause reported to the caller;
        // later steps are follow-up attempts (§7.6 `ChainExhausted`).
        let mut root_error: Option<ModelError> = None;
        for (index, step) in steps.iter().enumerate() {
            if index > 0 {
                let previous = &steps[index - 1];
                self.emit(
                    &ctx,
                    EventKind::FallbackSwitched {
                        profile: ctx.profile.clone(),
                        from: previous.model.remote_id.clone(),
                        to: step.model.remote_id.clone(),
                        reason: root_error
                            .as_ref()
                            .map_or_else(String::new, |err| err.class.as_str().to_owned()),
                    },
                );
            }
            match self.run_step(step, &steps, &req, &ctx).await {
                Ok(response) => return Ok(response),
                Err(err) => {
                    if ctx.cancel.is_cancelled() {
                        return Err(ModelError::new(ErrorClass::Cancelled, "cancelled"));
                    }
                    if is_terminal(&err.class) {
                        return Err(err);
                    }
                    if root_error.is_none() {
                        root_error = Some(err);
                    }
                }
            }
        }
        let mut error = root_error
            .unwrap_or_else(|| ModelError::new(ErrorClass::Unknown, "model chain exhausted"));
        if step_count > 1 {
            error.message = format!("{} — all {step_count} chain steps failed", error.message);
        }
        Err(error)
    }
}

/// Classes that end the whole call instead of moving to the next chain step (§7.6).
fn is_terminal(class: &ErrorClass) -> bool {
    matches!(
        class,
        ErrorClass::ContextLength
            | ErrorClass::ContentFilter
            | ErrorClass::Cancelled
            | ErrorClass::BadRequest
    )
}

/// Opaque reasoning tokens are only valid for the model that produced them (§6.2);
/// the executor knows the internal model id, the adapter only the remote one.
fn retarget_opaques(opaques: Vec<Opaque>, model_id: &dg_types::ModelId) -> Vec<Opaque> {
    opaques
        .into_iter()
        .map(|mut opaque| {
            opaque.model_id = model_id.clone();
            opaque
        })
        .collect()
}

/// Rough token estimate used when a provider omits usage (§7.5: `estimated = 1`).
fn estimate_usage(req: &ChatRequest, assembled: &Assembled) -> RawUsage {
    let mut chars: usize = req.system.iter().map(String::len).sum();
    chars += req
        .tools
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.json_schema.to_string().len())
        .sum::<usize>();
    for message in &req.messages {
        for block in &message.blocks {
            chars += block_chars(block);
        }
    }
    let out_chars = assembled.text.len() + assembled.reasoning.as_deref().map_or(0, str::len);
    RawUsage {
        input_uncached: estimate_tokens(chars),
        output: estimate_tokens(out_chars),
        ..Default::default()
    }
}

/// Counts full sent content chars to stay aligned with `dg_agents::tokens::chars_of_block` (§6.5).
fn block_chars(block: &dg_types::Block) -> usize {
    match block {
        dg_types::Block::Text { text, .. } => text.chars().count(),
        dg_types::Block::Reasoning { .. } => 0,
        dg_types::Block::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
        dg_types::Block::ToolResult { content, .. } => content.iter().map(block_chars).sum(),
        dg_types::Block::Image { .. } => 1000,
        dg_types::Block::File { path, note, .. } => {
            path.len() + note.as_ref().map_or(0, String::len) + 16
        }
    }
}

fn estimate_tokens(chars: usize) -> u64 {
    // `chars × ratio` with the §6.5 seed ratio; the context manager refines the
    // per-model ratio from real provider counts.
    ((chars as f64) / 3.5).ceil() as u64
}

fn secs_to_ms(seconds: u64) -> i64 {
    i64::try_from(seconds)
        .unwrap_or(i64::MAX / 1000)
        .saturating_mul(1000)
}

fn storage_error(err: dg_types::DgError) -> ModelError {
    ModelError::new(ErrorClass::Unknown, format!("storage error: {err}"))
}

/// Cheap non-cryptographic randomness for backoff jitter.
fn pseudo_random_unit() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    f64::from(nanos % 1_000_000) / 1_000_000.0
}
