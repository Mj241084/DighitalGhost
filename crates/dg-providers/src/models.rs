//! Model listing per protocol (§7.3).

use dg_types::{Endpoint, ModelError, Protocol, RemoteModel};

use crate::ProviderSettings;
use crate::http::HttpClient;
use crate::quirks::{self, join_url};
use crate::{anthropic, gemini, openai_chat, openai_responses};

/// Safety cap on pagination rounds (§7.3).
const MAX_PAGES: usize = 20;

/// Lists models of an endpoint with the protocol's own listing shape.
pub async fn list_models(
    client: &HttpClient,
    settings: &ProviderSettings,
    ep: &Endpoint,
    key: &str,
) -> Result<Vec<RemoteModel>, ModelError> {
    let http = client.client_for(Some(&ep.quirks), settings)?;
    let auth = quirks::auth_parts(ep.protocol, &ep.quirks, key);
    let headers = auth.headers;
    let query = auth.query;

    let models = match ep.protocol {
        Protocol::OpenaiChat => {
            let url = openai_chat::models_url(ep);
            let value = client
                .get_json(&http, &url, &headers, &query, ep.protocol)
                .await?;
            openai_chat::parse_models(&value)
        }
        Protocol::OpenaiResponses => {
            let url = openai_responses::models_url(ep);
            let value = client
                .get_json(&http, &url, &headers, &query, ep.protocol)
                .await?;
            openai_responses::parse_models(&value)
        }
        Protocol::Anthropic => {
            let url = anthropic::models_url(ep);
            let mut models = Vec::new();
            let mut after: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut page_query = query.clone();
                page_query.push(("limit".to_owned(), "1000".to_owned()));
                if let Some(cursor) = &after {
                    page_query.push(("after_id".to_owned(), cursor.clone()));
                }
                let value = client
                    .get_json(&http, &url, &headers, &page_query, ep.protocol)
                    .await?;
                let (page, next) = anthropic::parse_models(&value);
                models.extend(page);
                match next {
                    Some(cursor) => after = Some(cursor),
                    None => break,
                }
            }
            models
        }
        Protocol::Gemini => {
            let url = gemini::models_url(ep);
            let mut models = Vec::new();
            let mut token: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut page_query = query.clone();
                page_query.push(("pageSize".to_owned(), "1000".to_owned()));
                if let Some(cursor) = &token {
                    page_query.push(("pageToken".to_owned(), cursor.clone()));
                }
                let value = client
                    .get_json(&http, &url, &headers, &page_query, ep.protocol)
                    .await?;
                let (page, next) = gemini::parse_models(&value);
                models.extend(page);
                match next {
                    Some(cursor) => token = Some(cursor),
                    None => break,
                }
            }
            models
        }
    };
    Ok(models)
}

/// URL that a `list_models` call would hit (used by the "test endpoint" screen, §7.1).
#[must_use]
pub fn models_url_for(ep: &Endpoint) -> String {
    match ep.protocol {
        Protocol::OpenaiChat => openai_chat::models_url(ep),
        Protocol::OpenaiResponses => openai_responses::models_url(ep),
        Protocol::Anthropic => anthropic::models_url(ep),
        Protocol::Gemini => gemini::models_url(ep),
    }
}

/// Joins a base URL and the model path of an endpoint (diagnostics).
#[must_use]
pub fn joined_models_url(ep: &Endpoint) -> String {
    join_url(&ep.base_url, &quirks::models_path(&ep.quirks))
}
