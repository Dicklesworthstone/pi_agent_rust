use super::{
    Client, Error, ModelCatalogProviderConfig, NativeCatalogPage, NativeModelCatalog,
    OpenAiModelRow, Result, custom_authorization_header, deserialize_catalog_rows,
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

pub(super) fn catalog_request<'a>(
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
    let is_bearer = if route.needs_catalog_credential(Some(NativeModelCatalog::Anthropic)) {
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
    #[serde(deserialize_with = "deserialize_catalog_rows")]
    data: Vec<OpenAiModelRow>,
    has_more: bool,
    last_id: Option<String>,
}

pub(super) fn parse_page(body: &str) -> Result<NativeCatalogPage> {
    let page: ModelPage = serde_json::from_str(body).map_err(|err| {
        Error::api(format!(
            "invalid Anthropic model catalog page at line {}, column {}",
            err.line(),
            err.column()
        ))
    })?;
    let cursor = if page.has_more {
        let last = page.data.last().map(|row| &row.id);
        Some(page.last_id.filter(|id| Some(id) == last).ok_or_else(|| {
            Error::api("Anthropic model catalog has an invalid pagination cursor")
        })?)
    } else {
        None
    };
    Ok(NativeCatalogPage::from_rows(page.data, cursor, |row| {
        Some(row.id)
    }))
}
