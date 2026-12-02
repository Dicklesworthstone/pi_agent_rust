use super::{
    CatalogRow, Client, Error, MAX_FETCHED_MODEL_ID_BYTES, ModelCatalogProviderConfig,
    NativeCatalogPage, NativeModelCatalog, Result, deserialize_catalog_rows,
};
use crate::http::client::RequestBuilder;
use serde::Deserialize;
use serde::de::{SeqAccess, Visitor};
use url::Url;

pub(super) fn models_url(base_url: &str) -> Option<Url> {
    let mut url = Url::parse(base_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query_pairs().any(|(name, _)| {
            matches!(
                name.as_ref(),
                "pageSize" | "pageToken" | "page_size" | "page_token"
            )
        })
    {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/models") {
        path.to_owned()
    } else {
        format!("{path}/models")
    };
    url.set_path(&path);
    url.set_fragment(None);
    Some(url)
}

pub(super) fn catalog_request<'a>(
    client: &'a Client,
    url: &Url,
    api_key: &str,
    route: &ModelCatalogProviderConfig,
) -> Result<RequestBuilder<'a>> {
    let request = client
        .get(url.as_str())
        .header("Accept", "application/json");
    if !route.needs_catalog_credential(Some(NativeModelCatalog::Gemini)) {
        return Ok(request);
    }
    let key = api_key.trim();
    if key.is_empty() {
        return Err(Error::api("no api_key supplied for Gemini model discovery"));
    }
    request.try_header("x-goog-api-key", key)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPage {
    #[serde(deserialize_with = "deserialize_catalog_rows")]
    models: Vec<ModelRow>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct ModelRow {
    #[serde(rename = "name", deserialize_with = "deserialize_model_name")]
    id: String,
    #[serde(
        rename = "supportedGenerationMethods",
        default,
        deserialize_with = "supports_generation"
    )]
    can_generate: bool,
}

impl CatalogRow for ModelRow {
    fn model_id(&self) -> &str {
        &self.id
    }
}

fn deserialize_model_name<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<String, D::Error> {
    let name = String::deserialize(d)?;
    // Gemini inference embeds this ID as one literal URL path segment.
    let Some(id) = name.strip_prefix("models/").filter(|id| {
        !matches!(*id, "" | "." | "..")
            && id.len() <= MAX_FETCHED_MODEL_ID_BYTES
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }) else {
        return Err(serde::de::Error::custom(
            "invalid Gemini model resource name",
        ));
    };
    Ok(id.to_owned())
}

fn supports_generation<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<bool, D::Error> {
    struct Methods;
    impl<'de> Visitor<'de> for Methods {
        type Value = bool;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of Gemini generation method names")
        }
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut methods: A,
        ) -> std::result::Result<bool, A::Error> {
            let mut can_generate = false;
            while let Some(method) = methods.next_element::<String>()? {
                can_generate |= method == "generateContent";
            }
            Ok(can_generate)
        }
    }
    d.deserialize_seq(Methods)
}

pub(super) fn parse_page(body: &str) -> Result<NativeCatalogPage> {
    let page: ModelPage = serde_json::from_str(body).map_err(|err| {
        Error::api(format!(
            "invalid Gemini model catalog page at line {}, column {}",
            err.line(),
            err.column()
        ))
    })?;
    let cursor = page.next_page_token.filter(|token| !token.is_empty());
    if cursor
        .as_ref()
        .is_some_and(|token| token.len() > 8192 || token.chars().any(char::is_control))
    {
        return Err(Error::api("invalid Gemini model catalog page token"));
    }
    Ok(NativeCatalogPage::from_rows(page.models, cursor, |row| {
        row.can_generate.then_some(row.id)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_developer_api_routes_use_gemini_discovery() {
        let catalog_url = super::super::catalog_models_url;
        let base = "https://generativelanguage.googleapis.com/v1beta";
        assert_eq!(
            catalog_url("Gemini", base, "google-generative-ai").unwrap(),
            format!("{base}/models")
        );
        assert!(catalog_url("google-vertex", base, "google-vertex").is_none());
        assert!(catalog_url("google-gemini-cli", base, "google-gemini-cli").is_none());
        assert!(models_url("https://gateway.test/v1beta?pageToken=start").is_none());
        assert!(models_url("https://account:key@gateway.test/v1beta").is_none());
        assert_eq!(
            models_url("https://gateway.test/prefix/v1?tenant=a#frag")
                .unwrap()
                .as_str(),
            "https://gateway.test/prefix/v1/models?tenant=a"
        );
    }

    #[test]
    fn model_ids_are_single_literal_inference_path_segments() {
        for bad in [
            "gemini-a",
            "models/",
            "models/..",
            "models/a/b",
            "models/a%2Fb",
            "models/a?key=x",
            "models/a:predict",
        ] {
            let page = serde_json::json!({"models":[{"name":bad,"supportedGenerationMethods":["generateContent"]}]});
            assert!(parse_page(&page.to_string()).is_err(), "{bad}");
        }
    }
}
