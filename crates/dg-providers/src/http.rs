//! HTTP transport: shared client (timeouts, keepalive, proxy) and connection probes
//! (§7.1, §24.2, §24.4).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use dg_types::{Endpoint, ErrorClass, ModelError, Protocol, Quirks};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::ProviderSettings;
use crate::errors;

/// Connection-probe timeout (§24.2).
pub const PROBE_TIMEOUT_S: u64 = 5;

/// Parameters of one streaming POST.
pub struct StreamRequest<'a> {
    /// Absolute request URL.
    pub url: &'a str,
    /// Credential and static headers.
    pub headers: &'a [(String, String)],
    /// Query parameters (`alt=sse`, `key=…`).
    pub query: &'a [(String, String)],
    /// JSON body.
    pub body: &'a Value,
    /// Per-call cancellation token (§2.2).
    pub cancel: &'a CancellationToken,
    /// Protocol, for error classification.
    pub protocol: Protocol,
}

/// Shared HTTP client factory.
///
/// `net.proxy` defaults to `system`, which here means "whatever reqwest resolves
/// from the environment"; `none` disables proxying and an explicit
/// `http://…` / `socks5://…` value is applied to all schemes (§24.4).
pub struct HttpClient {
    default_client: reqwest::Client,
    default_proxy: String,
    cached: Mutex<HashMap<String, reqwest::Client>>,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("default_proxy", &self.default_proxy)
            .finish()
    }
}

impl HttpClient {
    /// Builds the transport from provider settings.
    pub fn new(settings: &ProviderSettings) -> Result<Self, ModelError> {
        let default_proxy = settings.net_proxy.clone();
        let default_client = build_client(settings, &default_proxy)?;
        Ok(Self {
            default_client,
            default_proxy,
            cached: Mutex::new(HashMap::new()),
        })
    }

    /// Client to use for an endpoint, honoring `quirks.proxy` (§24.4).
    pub fn client_for(
        &self,
        quirks: Option<&Quirks>,
        settings: &ProviderSettings,
    ) -> Result<reqwest::Client, ModelError> {
        let proxy = quirks
            .and_then(|q| q.proxy.clone())
            .unwrap_or_else(|| self.default_proxy.clone());
        if proxy == self.default_proxy {
            return Ok(self.default_client.clone());
        }
        if let Some(existing) = self
            .cached
            .lock()
            .expect("http client cache poisoned")
            .get(&proxy)
        {
            return Ok(existing.clone());
        }
        let client = build_client(settings, &proxy)?;
        self.cached
            .lock()
            .expect("http client cache poisoned")
            .insert(proxy, client.clone());
        Ok(client)
    }

    /// Sends a streaming POST and returns the raw response.
    ///
    /// Non-success statuses are turned into classified [`ModelError`]s here so the
    /// executor never sees an error body as stream data.
    pub async fn send_stream(
        &self,
        client: &reqwest::Client,
        request: StreamRequest<'_>,
    ) -> Result<reqwest::Response, ModelError> {
        let mut builder = client
            .post(request.url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        if !request.query.is_empty() {
            builder = builder.query(request.query);
        }
        for (name, value) in request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let payload = serde_json::to_vec(request.body)
            .map_err(|e| ModelError::new(ErrorClass::BadRequest, format!("encode request: {e}")))?;

        let response = tokio::select! {
            biased;
            () = request.cancel.cancelled() => {
                return Err(ModelError::new(ErrorClass::Cancelled, "cancelled before send"));
            }
            result = builder.body(payload).send() => {
                result.map_err(|e| errors::classify_transport(&e, "send request"))?
            }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = errors::retry_after(response.headers());
            let text = response.text().await.unwrap_or_default();
            return Err(errors::classify_status(
                request.protocol,
                status.as_u16(),
                &text,
                retry_after,
            ));
        }
        Ok(response)
    }

    /// Sends a GET and decodes the JSON body.
    pub async fn get_json(
        &self,
        client: &reqwest::Client,
        url: &str,
        headers: &[(String, String)],
        query: &[(String, String)],
        protocol: dg_types::Protocol,
    ) -> Result<Value, ModelError> {
        let mut request = client.get(url).header("accept", "application/json");
        if !query.is_empty() {
            request = request.query(query);
        }
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .send()
            .await
            .map_err(|e| errors::classify_transport(&e, "list models"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| errors::classify_transport(&e, "read models response"))?;
        if !status.is_success() {
            return Err(errors::classify_status(
                protocol,
                status.as_u16(),
                &text,
                None,
            ));
        }
        serde_json::from_str(&text).map_err(|e| {
            ModelError::new(
                ErrorClass::Unknown,
                format!("models response is not JSON: {e}"),
            )
        })
    }
}

/// Builds a client with the §24.4 transport parameters.
fn build_client(settings: &ProviderSettings, proxy: &str) -> Result<reqwest::Client, ModelError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(settings.connect_timeout_s.max(1)))
        .tcp_keepalive(Duration::from_secs(settings.tcp_keepalive_s.max(1)))
        .http2_keep_alive_interval(Duration::from_secs(settings.http2_keepalive_s.max(1)))
        .http2_keep_alive_timeout(Duration::from_secs(settings.http2_keepalive_s.max(1)))
        .pool_idle_timeout(Duration::from_secs(settings.pool_idle_s.max(1)))
        .user_agent(concat!("digitalghost/", env!("CARGO_PKG_VERSION")));

    match proxy {
        "none" => {
            builder = builder.no_proxy();
        }
        "" | "system" => {}
        other => {
            let parsed = reqwest::Proxy::all(other).map_err(|e| {
                ModelError::new(
                    ErrorClass::BadRequest,
                    format!("invalid proxy `{other}`: {e}"),
                )
            })?;
            builder = builder.proxy(parsed);
        }
    }

    builder
        .build()
        .map_err(|e| ModelError::new(ErrorClass::Network, format!("build http client: {e}")))
}

/// True when the endpoint host accepts a TCP connection.
///
/// §24.2 asks for a TCP **and** TLS probe. Only the TCP half is implemented in this
/// session (see the deviation list in `STATUS.md`); a TLS handshake probe needs a
/// direct `rustls` dependency and is deferred.
pub async fn tcp_probe(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let port = url.port_or_known_default().unwrap_or(match url.scheme() {
        "http" => 80,
        _ => 443,
    });
    let target = format!("{host}:{port}");
    matches!(
        tokio::time::timeout(
            Duration::from_secs(PROBE_TIMEOUT_S),
            tokio::net::TcpStream::connect(target)
        )
        .await,
        Ok(Ok(_))
    )
}

/// Host name of an endpoint URL, for logs and circuit keys.
#[must_use]
pub fn host_of(base_url: &str, endpoint: &Endpoint) -> String {
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| endpoint.name.clone())
}
