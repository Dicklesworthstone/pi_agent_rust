use super::{
    Client, DiscoveredModels, Error, HashSet, MAX_FETCHED_CATALOG_BYTES,
    MAX_FETCHED_MODEL_BYTES_PER_PROVIDER, MAX_FETCHED_MODELS_PER_PROVIDER,
    ModelCatalogProviderConfig, OpenAiModelRow, Result, custom_authorization_header,
    deserialize_openai_model_rows, normalize_model_ids, read_catalog_page,
};
use crate::auth::unmark_anthropic_oauth_bearer_token;
use crate::http::client::RequestBuilder;
use crate::providers::anthropic::{
    ANTHROPIC_API_VERSION, anthropic_oauth_beta_flags, bearer_token_from_authorization_header,
    is_anthropic_bearer_token,
};
use serde::Deserialize;
use url::Url;

pub(super) fn models_url(base_url: &str) -> Option<Url> {
    let mut url = Url::parse(base_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url
            .query_pairs()
            .any(|(key, _)| matches!(key.as_ref(), "limit" | "before_id" | "after_id"))
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let path = if let Some(root) = path.strip_suffix("/v1/messages") {
        format!("{root}/v1/models")
    } else if path.ends_with("/v1/models") {
        path.to_string()
    } else if path.ends_with("/v1") {
        format!("{path}/models")
    } else {
        format!("{path}/v1/models")
    };
    url.set_path(&path);
    url.set_fragment(None);
    Some(url)
}

fn catalog_request<'a>(
    client: &'a Client,
    url: &Url,
    provider: &str,
    api_key: &str,
    route: &ModelCatalogProviderConfig,
) -> Result<RequestBuilder<'a>> {
    let mut request = client
        .get(url.as_str())
        .header("Accept", "application/json")
        .header("anthropic-version", ANTHROPIC_API_VERSION);
    let is_bearer = if route.needs_catalog_credential(true) {
        let key = api_key.trim();
        if key.is_empty() {
            return Err(Error::api(
                "no api_key supplied for Anthropic model discovery",
            ));
        }
        let marked = unmark_anthropic_oauth_bearer_token(key);
        let key = marked.unwrap_or(key);
        let oauth = marked.is_some() || is_anthropic_bearer_token(provider, key);
        if oauth || route.auth_header {
            request = request.try_header("Authorization", format!("Bearer {key}"))?;
        } else {
            request = request.try_header("x-api-key", key)?;
        }
        oauth
    } else {
        custom_authorization_header(route)
            .and_then(bearer_token_from_authorization_header)
            .is_some_and(|key| is_anthropic_bearer_token(provider, &key))
    };
    if is_bearer {
        request = request.try_header("anthropic-beta", anthropic_oauth_beta_flags())?;
    }
    Ok(request)
}

#[derive(Deserialize)]
struct ModelPage {
    #[serde(deserialize_with = "deserialize_openai_model_rows")]
    data: Vec<OpenAiModelRow>,
    has_more: bool,
    last_id: Option<String>,
}

pub(super) async fn fetch(
    client: &Client,
    provider: &str,
    api_key: &str,
    route: &ModelCatalogProviderConfig,
    url: &str,
) -> Result<DiscoveredModels> {
    let mut base =
        Url::parse(url).map_err(|_| Error::api("invalid Anthropic model catalog URL"))?;
    base.query_pairs_mut().append_pair("limit", "1000");
    let mut next = base.clone();
    let mut cursors = HashSet::new();
    let mut ids = Vec::new();
    let mut id_bytes = 0;
    let mut bytes_left = MAX_FETCHED_CATALOG_BYTES;
    // Even a gateway returning just one row per page must finish promptly.
    for _ in 0..64 {
        let request = catalog_request(client, &next, provider, api_key, route)?;
        let body =
            read_catalog_page(request, provider, api_key, route, next.as_str(), bytes_left).await?;
        bytes_left -= body.len();
        let page: ModelPage = serde_json::from_slice(&body).map_err(|err| {
            Error::api(format!(
                "invalid Anthropic model catalog page at line {}, column {}",
                err.line(),
                err.column()
            ))
        })?;
        let next_cursor = if page.has_more {
            let last = page.data.last().map(|row| &row.id);
            let cursor = page.last_id.filter(|id| Some(id) == last).ok_or_else(|| {
                Error::api("Anthropic model catalog has an invalid pagination cursor")
            })?;
            Some(cursor)
        } else {
            None
        };
        for row in page.data {
            id_bytes += row.id.len();
            if ids.len() >= MAX_FETCHED_MODELS_PER_PROVIDER
                || id_bytes > MAX_FETCHED_MODEL_BYTES_PER_PROVIDER
            {
                return Err(Error::api(
                    "Anthropic model catalog exceeds the model-ID budget",
                ));
            }
            ids.push(row.id);
        }
        let Some(cursor) = next_cursor else {
            return Ok(normalize_model_ids(provider, ids)?.into());
        };
        if !cursors.insert(cursor.clone()) {
            return Err(Error::api(
                "Anthropic model catalog repeated a pagination cursor",
            ));
        }
        next = base.clone();
        next.query_pairs_mut().append_pair("after_id", &cursor);
    }
    Err(Error::api(
        "Anthropic model catalog exceeds the pagination limit",
    ))
}
