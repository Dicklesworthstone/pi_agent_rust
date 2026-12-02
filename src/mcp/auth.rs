//! Native MCP OAuth. Secrets live in private per-server credential files.
//!
//! A login epoch identifies an account/session; refresh only advances its
//! revision. Transport bindings pin the first epoch they see, so delayed
//! cleanup for an old session can never borrow a newly signed-in account.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use url::Url;

use super::config::McpOAuthConfig;
use crate::agent_cx::AgentCx;
use crate::auth::{AuthCredential, AuthStorage};
use crate::error::{Error, Result};

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const FLOW_TIMEOUT: Duration = Duration::from_secs(300);
const LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_LIMIT: usize = 64 * 1024;
const STORE_KEY: &str = "mcp_oauth_v1";
type Admission = Arc<dyn Fn() -> Result<()> + Send + Sync>;

fn error(code: &str, message: &'static str) -> Error {
    Error::tool("mcp", format!("[MCP_AUTH_{code}] {message}"))
}

fn required() -> Error {
    error(
        "REQUIRED",
        "this MCP server requires login; use /mcp reauth",
    )
}

fn storage_error() -> Error {
    error(
        "STORE",
        "cannot safely read or persist the MCP credential store",
    )
}

fn check_owner(owner: &AgentCx) -> Result<()> {
    if !owner.capabilities().io || !owner.capabilities().time {
        return Err(error(
            "CAPABILITY_DENIED",
            "MCP authentication requires I/O and timer capabilities",
        ));
    }
    owner
        .checkpoint()
        .map_err(|_| error("CANCELLED", "MCP authentication was cancelled"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn nonce() -> String {
    let mut bytes = [0_u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Clone, Default)]
enum ObservedLogin {
    #[default]
    Unobserved,
    Anonymous,
    Epoch(String),
}

#[derive(Clone)]
pub struct AuthBinding {
    path: PathBuf,
    identity: String,
    resource: String,
    observed: Arc<Mutex<ObservedLogin>>,
    managed: Arc<AtomicBool>,
    static_fingerprint: Option<String>,
    static_authorization: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    identity: String,
    resource: String,
    epoch: String,
    revision: String,
    revoked: bool,
    credentials: Option<Credentials>,
    /// An explicit reauth/unauth may take over this exact authored header.
    /// A different header never inherits an older managed grant implicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    static_fingerprint: Option<String>,
}

enum ExpectedWrite {
    /// A browser login may replace the same account after its token rotated.
    Epoch(Option<String>),
    /// Refresh must replace exactly the token set it exchanged.
    Revision(Option<(String, String)>),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    issuer: String,
    token_endpoint: String,
    client_id: String,
    client_secret: Option<String>,
    auth_method: String,
    scope: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    /// The resource the server's metadata advertised when it is a broader
    /// identifier than the configured endpoint; tokens are requested for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource: Option<String>,
}

struct Attempt(Arc<AtomicBool>);

impl Drop for Attempt {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl AuthBinding {
    pub(crate) fn new(global_dir: &Path, identity: &str, resource_url: &str) -> Result<Self> {
        let parsed = Url::parse(resource_url).map_err(|_| {
            error(
                "CONFIG",
                "the MCP endpoint is not a valid absolute HTTP URL",
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(error(
                "CONFIG",
                "the MCP endpoint must be HTTP(S) without URL credentials or a fragment",
            ));
        }
        let digest = sha2::Sha256::digest(format!("{identity}\0{resource_url}").as_bytes());
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        Ok(Self {
            path: global_dir.join("mcp-auth").join(format!("{key}.json")),
            identity: identity.to_string(),
            resource: resource_url.to_string(),
            observed: Arc::new(Mutex::new(ObservedLogin::Unobserved)),
            managed: Arc::new(AtomicBool::new(false)),
            static_fingerprint: None,
            static_authorization: None,
        })
    }

    pub(crate) fn for_static_authorization(mut self, fingerprint: String) -> Self {
        self.static_fingerprint = Some(fingerprint);
        self
    }

    pub(crate) fn with_static_authorization(mut self, value: Option<String>) -> Self {
        self.static_authorization = value;
        self
    }

    fn applies(&self, record: &Record) -> bool {
        self.static_fingerprint
            .as_ref()
            .is_none_or(|fingerprint| record.static_fingerprint.as_ref() == Some(fingerprint))
    }

    /// Called in the manager's blocking construction phase. A revoked record
    /// still owns the header: logout must never restore a stale bearer.
    pub(crate) fn has_managed_record(&self) -> Result<bool> {
        self.read_sync()
            .map(|record| record.as_ref().is_some_and(|record| self.applies(record)))
    }

    fn observe(&self, record: Option<&Record>) -> Result<()> {
        let mut observed = self
            .observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (&*observed, record) {
            (ObservedLogin::Unobserved, None) => *observed = ObservedLogin::Anonymous,
            (ObservedLogin::Unobserved, Some(record)) => {
                *observed = ObservedLogin::Epoch(record.epoch.clone());
            }
            (ObservedLogin::Anonymous, None) => {}
            (ObservedLogin::Epoch(epoch), Some(record)) if epoch == &record.epoch => {}
            _ => {
                return Err(error(
                    "CHANGED",
                    "the MCP login changed; reconnect before using this session",
                ));
            }
        }
        drop(observed);
        Ok(())
    }

    fn read_sync(&self) -> Result<Option<Record>> {
        let metadata = match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return if self.managed.load(Ordering::Acquire) {
                    Err(required())
                } else {
                    Ok(None)
                };
            }
            Err(_) => return Err(storage_error()),
        };
        self.managed.store(true, Ordering::Release);
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > 256 * 1024 {
            return Err(storage_error());
        }
        let store = AuthStorage::load_with_lock_timeout(self.path.clone(), LOCK_TIMEOUT)
            .map_err(|_| storage_error())?;
        let Some(AuthCredential::Unknown(value)) = store.get(STORE_KEY) else {
            // AuthStorage tolerates malformed legacy JSON; managed MCP records
            // must instead fail closed rather than downgrade to anonymous.
            return Err(storage_error());
        };
        let record: Record = serde_json::from_value(value.clone()).map_err(|_| storage_error())?;
        if record.version != 1
            || record.identity != self.identity
            || record.resource != self.resource
            || record.epoch.is_empty()
            || record.revision.is_empty()
            || record.revoked == record.credentials.is_some()
        {
            return Err(storage_error());
        }
        Ok(Some(record))
    }

    async fn read(&self) -> Result<Option<Record>> {
        let binding = self.clone();
        asupersync::runtime::spawn_blocking(move || binding.read_sync()).await
    }

    fn prepare_directory(&self) -> Result<()> {
        let parent = self.path.parent().ok_or_else(storage_error)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(|_| storage_error())?;
        let metadata = std::fs::symlink_metadata(parent).map_err(|_| storage_error())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(storage_error());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(error(
                    "STORE",
                    "the MCP credential directory must be private (mode 0700)",
                ));
            }
        }
        Ok(())
    }

    fn write_sync(
        &self,
        expected: Option<(String, String)>,
        record: Record,
        check: Option<Admission>,
    ) -> Result<()> {
        self.write_with_expectation(ExpectedWrite::Revision(expected), record, check)
    }

    fn write_with_expectation(
        &self,
        expected: ExpectedWrite,
        record: Record,
        check: Option<Admission>,
    ) -> Result<()> {
        self.prepare_directory()?;
        let _transaction = crate::file_lock::DirLock::acquire_for(
            &self.path.with_extension("transaction"),
            LOCK_TIMEOUT,
        )
        .map_err(|_| storage_error())?;
        let current = self.read_sync()?;
        let matches_current = match expected {
            ExpectedWrite::Epoch(epoch) => {
                current.as_ref().map(|record| record.epoch.as_str()) == epoch.as_deref()
            }
            ExpectedWrite::Revision(version) => {
                current
                    .as_ref()
                    .map(|record| (record.epoch.clone(), record.revision.clone()))
                    == version
            }
        };
        if !matches_current {
            return Err(error(
                "SUPERSEDED",
                "a newer MCP login or logout superseded this operation",
            ));
        }
        if let Some(check) = check {
            check()?;
        }
        // This is the commit admission point. All MCP writers hold the outer
        // transaction lock; a cancellation after admission cannot roll back an
        // atomic AuthStorage save that has already entered persistence.
        let mut store = AuthStorage::empty_at(self.path.clone());
        store.set(
            STORE_KEY,
            AuthCredential::Unknown(serde_json::to_value(record).map_err(|_| storage_error())?),
        );
        store.save().map_err(|_| storage_error())?;
        self.managed.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) async fn forget(&self) -> Result<()> {
        let owner = AgentCx::for_current_or_request();
        check_owner(&owner)?;
        let active = Arc::new(AtomicBool::new(true));
        let _attempt = Attempt(Arc::clone(&active));
        let binding = self.clone();
        asupersync::runtime::spawn_blocking(move || {
            let _owner = owner.cx().clone().set_current_restricted();
            let check: Admission = Arc::new(move || {
                if !active.load(Ordering::Acquire) {
                    return Err(error("CANCELLED", "MCP logout was cancelled"));
                }
                check_owner(&owner)
            });
            binding.forget_sync(&check)
        })
        .await
    }

    fn forget_sync(&self, check: &Admission) -> Result<()> {
        check()?;
        self.prepare_directory()?;
        let _transaction = crate::file_lock::DirLock::acquire_for(
            &self.path.with_extension("transaction"),
            LOCK_TIMEOUT,
        )
        .map_err(|_| storage_error())?;
        // Logout is also a recovery path for a corrupt credential file.
        // Check withdrawal after waiting for the lock and immediately before
        // admitting the atomic tombstone write.
        check()?;
        let previous = self.read_sync().ok().flatten();
        let record = Record {
            version: 1,
            identity: self.identity.clone(),
            resource: self.resource.clone(),
            epoch: nonce(),
            revision: nonce(),
            revoked: true,
            credentials: None,
            static_fingerprint: self
                .static_fingerprint
                .clone()
                .or_else(|| previous.and_then(|record| record.static_fingerprint)),
        };
        let mut store = AuthStorage::empty_at(self.path.clone());
        store.set(
            STORE_KEY,
            AuthCredential::Unknown(serde_json::to_value(record).map_err(|_| storage_error())?),
        );
        store.save().map_err(|_| storage_error())?;
        self.managed.store(true, Ordering::Release);
        Ok(())
    }

    /// RFC 8707 resource indicator: the advertised identifier when discovery
    /// adopted one, otherwise the configured endpoint.
    fn resource_indicator<'a>(&'a self, credentials: &'a Credentials) -> &'a str {
        credentials.resource.as_deref().unwrap_or(&self.resource)
    }

    pub(crate) async fn authorization_header(&self, allow_refresh: bool) -> Result<Option<String>> {
        let owner = AgentCx::for_current_or_request();
        check_owner(&owner)?;
        let record = self.read().await?.filter(|record| self.applies(record));
        self.observe(record.as_ref())?;
        let Some(record) = record else {
            return Ok(self.static_authorization.clone());
        };
        let credentials = record.credentials.as_ref().ok_or_else(required)?;
        validate_credentials(credentials)?;
        let expires = credentials.expires_at_ms.unwrap_or(i64::MAX);
        if allow_refresh
            && expires <= now_ms().saturating_add(60_000)
            && credentials.refresh_token.is_some()
        {
            self.refresh_owned(record, owner.clone()).await?;
            check_owner(&owner)?;
            let updated = self.read().await?;
            self.observe(updated.as_ref())?;
            return header_for(updated.as_ref().ok_or_else(required)?).map(Some);
        }
        header_for(&record).map(Some)
    }

    async fn refresh_owned(&self, record: Record, owner: AgentCx) -> Result<()> {
        check_owner(&owner)?;
        if !owner.capabilities().spawn {
            return Err(error(
                "CAPABILITY_DENIED",
                "refresh requires the owner's task-spawn capability",
            ));
        }
        let runtime = asupersync::runtime::Runtime::current_handle()
            .ok_or_else(|| error("RUNTIME", "MCP token refresh requires an active runtime"))?;
        let binding = self.clone();
        let (sender, receiver) = futures::channel::oneshot::channel();
        {
            // Current-Cx guards must not remain in the async state across an
            // await; the owned worker reinstalls this owner on every poll.
            let _admission = owner.cx().clone().set_current_restricted();
            drop(
                runtime
                    .try_spawn(async move {
                        // Once token rotation has been sent, losing the waiting request
                        // must not discard its replacement refresh token. Mask only this
                        // bounded completion task, under the original effect capabilities.
                        let operation = bounded(binding.refresh(record), Duration::from_secs(120));
                        let mut operation = std::pin::pin!(operation);
                        let result = poll_fn(|task| {
                            let _scope = owner.cx().clone().set_current_restricted();
                            owner.masked(|| operation.as_mut().poll(task))
                        })
                        .await;
                        let _ = sender.send(result);
                    })
                    .map_err(|_| error("RUNTIME", "cannot start the bounded MCP token refresh"))?,
            );
        }
        receiver.await.map_err(|_| {
            error(
                "REFRESH",
                "MCP refresh stopped before credentials were saved",
            )
        })?
    }

    async fn refresh(&self, original: Record) -> Result<()> {
        let binding = self.clone();
        let refresh_lock = asupersync::runtime::spawn_blocking(move || {
            binding.prepare_directory()?;
            crate::file_lock::DirLock::acquire_for(
                &binding.path.with_extension("refresh"),
                LOCK_TIMEOUT,
            )
            .map_err(|_| storage_error())
        })
        .await?;
        let current = self.read().await?.ok_or_else(required)?;
        if current.epoch != original.epoch || current.revoked {
            return Err(error(
                "SUPERSEDED",
                "MCP login was replaced or removed before refresh",
            ));
        }
        if current.revision != original.revision {
            // A serialized peer already refreshed. It must have left a usable
            // token, not merely changed a bookkeeping field.
            header_for(&current)?;
            return Ok(());
        }
        let credentials = current.credentials.as_ref().ok_or_else(required)?;
        validate_credentials(credentials)?;
        let refresh_token = credentials.refresh_token.as_deref().ok_or_else(required)?;
        let mut fields = vec![
            ("grant_type".to_string(), "refresh_token".to_string()),
            ("refresh_token".to_string(), refresh_token.to_string()),
            (
                "resource".to_string(),
                self.resource_indicator(credentials).to_string(),
            ),
        ];
        let value = token_request(credentials, &mut fields).await?;
        let updated_credentials = parse_tokens(&value, credentials.clone())?;
        let expected = Some((current.epoch.clone(), current.revision.clone()));
        let updated = Record {
            revision: nonce(),
            credentials: Some(updated_credentials),
            ..current
        };
        let binding = self.clone();
        asupersync::runtime::spawn_blocking(move || {
            // Retain serialization through an admitted save even if the owned
            // completion deadline expires while persistence is queued/running.
            let _refresh_lock = refresh_lock;
            binding.write_sync(expected, updated, None)
        })
        .await
    }

    pub(crate) async fn reauthenticate(
        &self,
        configuration: McpOAuthConfig,
        on_url: Arc<dyn Fn(&str) + Send + Sync>,
        check: Admission,
    ) -> Result<()> {
        let owner = AgentCx::for_current_or_request();
        check_owner(&owner)?;
        check()?;
        let active = Arc::new(AtomicBool::new(true));
        let _attempt = Attempt(Arc::clone(&active));
        let checked: Admission = Arc::new(move || {
            if !active.load(Ordering::Acquire) {
                return Err(error("CANCELLED", "MCP login was cancelled"));
            }
            check()
        });
        bounded(
            self.login(configuration, on_url, checked, owner),
            FLOW_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_lines)] // one linear PKCE authorization-code flow
    async fn login(
        &self,
        configuration: McpOAuthConfig,
        on_url: Arc<dyn Fn(&str) + Send + Sync>,
        check: Admission,
        owner: AgentCx,
    ) -> Result<()> {
        check_owner(&owner)?;
        checked_url(&self.resource)?;
        configuration.validate_resolved().map_err(|_| {
            error(
                "CONFIG",
                "configured OAuth client or loopback callback settings are invalid",
            )
        })?;
        check()?;
        let old = self.read().await?;
        let expected_epoch = old.as_ref().map(|record| record.epoch.clone());
        let metadata = discover(&self.resource, &check).await?;
        check()?;
        let (listeners, redirect_uri) = bind_callback(&configuration)?;
        let mut credentials =
            register_client(&metadata, &configuration, &redirect_uri, &check).await?;
        let verifier = nonce();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(sha2::Sha256::digest(verifier.as_bytes()));
        let state = nonce();
        let mut authorization = checked_url(&metadata.authorization_endpoint)?;
        let prompt = authorization_prompt(&configuration, credentials.scope.as_deref());
        if authorization
            .query_pairs()
            .any(|(name, _)| conflicting_authorization_parameter(&name, prompt.is_some()))
        {
            return Err(error(
                "METADATA",
                "authorization endpoint contains conflicting OAuth parameters",
            ));
        }
        authorization
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &credentials.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", self.resource_indicator(&credentials));
        if let Some(scope) = &credentials.scope {
            authorization.query_pairs_mut().append_pair("scope", scope);
        }
        if let Some(prompt) = prompt {
            authorization
                .query_pairs_mut()
                .append_pair("prompt", prompt);
        }
        check()?;
        on_url(authorization.as_str());
        let code = await_callback(
            listeners,
            &redirect_uri,
            &state,
            &metadata.issuer,
            metadata.require_iss,
            &check,
        )
        .await?;
        check()?;
        let mut fields = vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("code".to_string(), code),
            ("redirect_uri".to_string(), redirect_uri),
            ("code_verifier".to_string(), verifier),
            (
                "resource".to_string(),
                self.resource_indicator(&credentials).to_string(),
            ),
        ];
        let value = token_request(&credentials, &mut fields).await?;
        credentials = parse_tokens(&value, credentials)?;
        check()?;
        let record = Record {
            version: 1,
            identity: self.identity.clone(),
            resource: self.resource.clone(),
            epoch: nonce(),
            revision: nonce(),
            revoked: false,
            credentials: Some(credentials),
            static_fingerprint: self
                .static_fingerprint
                .clone()
                .or_else(|| old.and_then(|record| record.static_fingerprint)),
        };
        let binding = self.clone();
        asupersync::runtime::spawn_blocking(move || {
            let _scope = owner.cx().clone().set_current_restricted();
            check_owner(&owner)?;
            binding.write_with_expectation(
                ExpectedWrite::Epoch(expected_epoch),
                record,
                Some(check),
            )
        })
        .await
    }
}

fn header_for(record: &Record) -> Result<String> {
    if record.revoked {
        return Err(required());
    }
    let credentials = record.credentials.as_ref().ok_or_else(required)?;
    validate_credentials(credentials)?;
    if credentials
        .expires_at_ms
        .is_some_and(|expires| expires <= now_ms())
    {
        return Err(required());
    }
    Ok(format!("Bearer {}", credentials.access_token))
}

fn validate_credentials(credentials: &Credentials) -> Result<()> {
    checked_url(&credentials.issuer)?;
    checked_url(&credentials.token_endpoint)?;
    if let Some(resource) = &credentials.resource {
        checked_url(resource)?;
    }
    validate_string(&credentials.client_id, 4096)?;
    if !matches!(
        credentials.auth_method.as_str(),
        "none" | "client_secret_basic" | "client_secret_post"
    ) {
        return Err(error(
            "PROTOCOL",
            "unsupported OAuth token endpoint authentication method",
        ));
    }
    if credentials.auth_method != "none"
        && credentials
            .client_secret
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return Err(error(
            "PROTOCOL",
            "OAuth client authentication requires its registered secret",
        ));
    }
    validate_token(&credentials.access_token)
}

fn validate_string(value: &str, limit: usize) -> Result<()> {
    if value.is_empty() || value.len() > limit || value.chars().any(char::is_control) {
        Err(error(
            "PROTOCOL",
            "OAuth metadata or token response contained an invalid value",
        ))
    } else {
        Ok(())
    }
}

fn validate_token(value: &str) -> Result<()> {
    validate_string(value, 16 * 1024)?;
    if value.bytes().any(|byte| !byte.is_ascii_graphic()) {
        return Err(error(
            "PROTOCOL",
            "OAuth access token is not a valid HTTP bearer value",
        ));
    }
    Ok(())
}

async fn pause(duration: Duration) {
    let now = asupersync::Cx::current()
        .and_then(|cx| cx.timer_driver())
        .map_or_else(asupersync::time::wall_now, |timer| timer.now());
    asupersync::time::sleep(now, duration).await;
}

async fn bounded<T>(future: impl Future<Output = Result<T>>, timeout: Duration) -> Result<T> {
    match futures::future::select(Box::pin(future), Box::pin(pause(timeout))).await {
        futures::future::Either::Left((result, _)) => result,
        futures::future::Either::Right(((), _)) => {
            Err(error("TIMEOUT", "MCP authentication exceeded its deadline"))
        }
    }
}

#[derive(Clone)]
struct Metadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    auth_methods: Vec<String>,
    scope: Option<String>,
    require_iss: bool,
    resource: Option<String>,
}

fn checked_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)
        .map_err(|_| error("METADATA", "OAuth metadata contains an invalid URL"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.host().is_none()
    {
        return Err(error(
            "METADATA",
            "OAuth requires HTTPS endpoints (HTTP is allowed only on loopback), without URL credentials or fragments",
        ));
    }
    Ok(url)
}

fn string_field(value: &Value, name: &str) -> Result<String> {
    let text = value.get(name).and_then(Value::as_str).ok_or_else(|| {
        error(
            "METADATA",
            "OAuth metadata is missing a required string field",
        )
    })?;
    validate_string(text, 8192)?;
    Ok(text.to_string())
}

fn string_list(value: &Value, name: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = value.get(name) else {
        return Ok(None);
    };
    let values = value
        .as_array()
        .filter(|values| values.len() <= 64)
        .ok_or_else(|| error("METADATA", "OAuth metadata has an invalid string list"))?;
    values
        .iter()
        .map(|value| {
            let text = value
                .as_str()
                .ok_or_else(|| error("METADATA", "OAuth metadata has an invalid string list"))?;
            validate_string(text, 8192)?;
            Ok(text.to_string())
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn scope_string(value: &str) -> Result<Option<String>> {
    if value.len() > 8192
        || value
            .bytes()
            .any(|byte| !(byte == b' ' || byte.is_ascii_graphic()))
    {
        return Err(error("METADATA", "OAuth scope advertisement is malformed"));
    }
    let scope = value.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok((!scope.is_empty()).then_some(scope))
}

enum Probe {
    Found(Value),
    Missing,
    /// Kept so a failed discovery can say why the last usable-looking
    /// candidate was refused.
    Unusable(Error),
}

/// One discovery probe. A transport failure or timeout ends discovery. A
/// location that is absent, refused, or not JSON metadata only fails this
/// candidate, as in OMP and the MCP SDK: hosts commonly answer unrelated
/// well-known paths with an error or application page.
async fn fetch_json(url: &str) -> Result<Probe> {
    checked_url(url)?;
    bounded(
        async {
            let client = crate::http::client::Client::new();
            let response = client
                .get(url)
                .header("Accept", "application/json")
                .timeout(HTTP_TIMEOUT)
                .send()
                .await
                .map_err(|_| error("DISCOVERY", "cannot fetch OAuth discovery metadata"))?;
            if matches!(response.status(), 404 | 405) {
                return Ok(Probe::Missing);
            }
            if response.status() != 200 {
                return Ok(Probe::Unusable(error(
                    "DISCOVERY",
                    "OAuth discovery endpoint rejected the request",
                )));
            }
            let Ok(bytes) = response.bytes_limited(BODY_LIMIT).await else {
                return Ok(Probe::Unusable(error(
                    "DISCOVERY",
                    "OAuth discovery body exceeded its limit or could not be read",
                )));
            };
            Ok(match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => Probe::Found(value),
                Ok(_) => Probe::Unusable(error("METADATA", "OAuth metadata must be an object")),
                Err(_) => Probe::Unusable(error(
                    "METADATA",
                    "OAuth discovery endpoint did not return valid JSON",
                )),
            })
        },
        HTTP_TIMEOUT,
    )
    .await
}

/// RFC 9728 names the protected resource. Like the MCP SDK and OMP, accept
/// the configured endpoint or a same-origin path prefix of it, so a server
/// that advertises its origin (`https://mcp.example.com`) still matches its
/// `/mcp` endpoint. Trailing slashes do not distinguish identifiers.
fn covers_resource(advertised: &Url, configured: &Url) -> bool {
    let directory = |url: &Url| format!("{}/", url.path().trim_end_matches('/'));
    advertised.origin() == configured.origin()
        && advertised
            .query()
            .is_none_or(|query| configured.query() == Some(query))
        && directory(configured).starts_with(&directory(advertised))
}

fn same_identifier(left: &Url, right: &Url) -> bool {
    left.as_str().trim_end_matches('/') == right.as_str().trim_end_matches('/')
}

/// Split authentication parameters without treating commas inside quoted
/// metadata URLs as challenge separators. Ignore other authentication schemes.
fn bearer_parameters(header: &str) -> Result<HashMap<String, String>> {
    if header.len() > 16 * 1024 {
        return Err(error("METADATA", "OAuth challenge is too large"));
    }
    let mut segments = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    for (index, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            quoted = !quoted;
        }
        if ch == ',' && !quoted {
            segments.push(&header[start..index]);
            start = index + 1;
        }
    }
    if quoted || escaped {
        return Err(error(
            "METADATA",
            "OAuth challenge has an unterminated quoted value",
        ));
    }
    segments.push(&header[start..]);
    let mut active = false;
    let mut values = HashMap::new();
    for segment in segments {
        let mut segment = segment.trim();
        if let Some((scheme, rest)) = segment.split_once(char::is_whitespace)
            && scheme.eq_ignore_ascii_case("bearer")
        {
            if active {
                break;
            }
            active = true;
            segment = rest.trim();
        }
        if !active {
            continue;
        }
        let Some((key, raw)) = segment.split_once('=') else {
            break;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            break;
        }
        let raw = raw.trim();
        let value = if let Some(quoted) = raw.strip_prefix('"') {
            let quoted = quoted
                .strip_suffix('"')
                .ok_or_else(|| error("METADATA", "OAuth challenge has an invalid quoted value"))?;
            let mut value = String::new();
            let mut chars = quoted.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    value.push(chars.next().ok_or_else(|| {
                        error("METADATA", "OAuth challenge has an invalid escape")
                    })?);
                } else {
                    value.push(ch);
                }
            }
            value
        } else {
            if raw.chars().any(char::is_whitespace) {
                break;
            }
            raw.to_string()
        };
        if values.insert(key.to_ascii_lowercase(), value).is_some() {
            return Err(error(
                "METADATA",
                "OAuth challenge repeated an authentication parameter",
            ));
        }
    }
    Ok(values)
}

#[allow(clippy::too_many_lines)] // protected-resource then authorization-server discovery chain
async fn discover(resource: &str, check: &Admission) -> Result<Metadata> {
    let resource_url = checked_url(resource)?;
    check()?;
    let challenge = bounded(
        async {
            let client = crate::http::client::Client::new();
            let response = client
                .get(resource)
                .header("Accept", "application/json, text/event-stream")
                .timeout(HTTP_TIMEOUT)
                .send()
                .await
                .map_err(|_| {
                    error(
                        "DISCOVERY",
                        "cannot obtain the MCP authentication challenge",
                    )
                })?;
            let mut selected = HashMap::new();
            for (name, value) in response.headers() {
                if name.eq_ignore_ascii_case("www-authenticate") {
                    let parameters = bearer_parameters(value)?;
                    if parameters.contains_key("resource_metadata")
                        || parameters.contains_key("scope")
                    {
                        selected = parameters;
                        break;
                    }
                }
            }
            Ok(selected)
        },
        HTTP_TIMEOUT,
    )
    .await?;
    let mut origin = resource_url.clone();
    origin.set_path("/");
    origin.set_query(None);
    let mut candidates = Vec::new();
    if let Some(url) = challenge.get("resource_metadata") {
        checked_url(url)?;
        candidates.push(url.clone());
    } else {
        let path = resource_url.path().trim_end_matches('/');
        candidates.push(format!(
            "{}.well-known/oauth-protected-resource{path}",
            origin.as_str()
        ));
        let root = format!("{}.well-known/oauth-protected-resource", origin.as_str());
        if !candidates.contains(&root) {
            candidates.push(root);
        }
    }
    let mut resource_metadata = None;
    let mut advertised_resource = None;
    let mut mismatch = None;
    for candidate in candidates {
        check()?;
        let Probe::Found(metadata) = fetch_json(&candidate).await? else {
            continue;
        };
        let advertised = checked_url(&string_field(&metadata, "resource")?)?;
        if !covers_resource(&advertised, &resource_url) {
            // Another resource's document (a gateway's root, say) is not
            // this endpoint's; a later candidate may still describe it.
            mismatch = Some(error(
                "METADATA",
                "protected-resource metadata does not match the configured MCP endpoint",
            ));
            continue;
        }
        if advertised != resource_url {
            advertised_resource = Some(advertised.to_string());
        }
        resource_metadata = Some(metadata);
        break;
    }
    if resource_metadata.is_none()
        && let Some(mismatch) = mismatch
    {
        return Err(mismatch);
    }
    if challenge.contains_key("resource_metadata") && resource_metadata.is_none() {
        return Err(error(
            "DISCOVERY",
            "the advertised protected-resource metadata is unavailable",
        ));
    }
    let issuers = match resource_metadata.as_ref() {
        Some(metadata) => string_list(metadata, "authorization_servers")?,
        None => None,
    };
    // Without advertised authorization servers the MCP origin stands in for
    // one. Its own metadata then names the real issuer, which may be another
    // host (Atlassian's origin advertises `https://cf.mcp.atlassian.com`).
    let (issuers, origin_fallback) = match issuers {
        Some(issuers) if issuers.is_empty() => {
            return Err(error(
                "METADATA",
                "protected-resource metadata advertised no authorization servers",
            ));
        }
        Some(issuers) => (issuers, false),
        None => (vec![origin.to_string()], true),
    };
    let scope = if let Some(scope) = challenge.get("scope") {
        scope_string(scope)?
    } else if let Some(metadata) = resource_metadata.as_ref() {
        string_list(metadata, "scopes_supported")?
            .map(|values| scope_string(&values.join(" ")))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let mut mismatch = None;
    let mut unusable = None;
    for issuer in issuers {
        check()?;
        let issuer_url = checked_url(&issuer)?;
        if issuer_url.query().is_some() {
            return Err(error(
                "METADATA",
                "OAuth issuer URLs must not contain a query",
            ));
        }
        let mut issuer_origin = issuer_url.clone();
        issuer_origin.set_path("/");
        let suffix = issuer_url.path().trim_end_matches('/');
        let base = issuer_url.as_str().trim_end_matches('/');
        let mut candidates = Vec::with_capacity(4);
        for candidate in [
            format!(
                "{}.well-known/oauth-authorization-server{suffix}",
                issuer_origin.as_str()
            ),
            format!(
                "{}.well-known/openid-configuration{suffix}",
                issuer_origin.as_str()
            ),
            format!("{base}/.well-known/openid-configuration"),
            // The path-appended RFC 8414 compatibility form, the only one
            // Plane serves for its path-scoped issuer.
            format!("{base}/.well-known/oauth-authorization-server"),
        ] {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        for candidate in candidates {
            check()?;
            let value = match fetch_json(&candidate).await? {
                Probe::Found(value) => value,
                Probe::Missing => continue,
                Probe::Unusable(err) => {
                    unusable = Some(err);
                    continue;
                }
            };
            let advertised_issuer = checked_url(&string_field(&value, "issuer")?)?;
            if !origin_fallback && !same_identifier(&advertised_issuer, &issuer_url) {
                // Never adopt an identity the resource did not advertise, but
                // a later candidate may hold this issuer's own document.
                mismatch = Some(error(
                    "METADATA",
                    "authorization-server metadata issuer does not match its advertised identity",
                ));
                continue;
            }
            if advertised_issuer.query().is_some() {
                return Err(error(
                    "METADATA",
                    "OAuth issuer URLs must not contain a query",
                ));
            }
            if string_list(&value, "code_challenge_methods_supported")?
                .is_none_or(|methods| !methods.iter().any(|method| method == "S256"))
            {
                return Err(error(
                    "PKCE",
                    "the authorization server does not support PKCE S256",
                ));
            }
            if string_list(&value, "response_types_supported")?
                .is_some_and(|types| !types.iter().any(|kind| kind == "code"))
            {
                return Err(error(
                    "METADATA",
                    "the authorization server does not support authorization codes",
                ));
            }
            let authorization_endpoint = string_field(&value, "authorization_endpoint")?;
            let token_endpoint = string_field(&value, "token_endpoint")?;
            checked_url(&authorization_endpoint)?;
            checked_url(&token_endpoint)?;
            let registration_endpoint = value
                .get("registration_endpoint")
                .map(|_| string_field(&value, "registration_endpoint"))
                .transpose()?;
            if let Some(endpoint) = &registration_endpoint {
                checked_url(endpoint)?;
            }
            let auth_methods = string_list(&value, "token_endpoint_auth_methods_supported")?
                .unwrap_or_else(|| vec!["client_secret_basic".to_string()]);
            let require_iss = match value.get("authorization_response_iss_parameter_supported") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => {
                    return Err(error(
                        "METADATA",
                        "authorization response issuer metadata must be a boolean",
                    ));
                }
            };
            return Ok(Metadata {
                issuer: advertised_issuer.to_string(),
                authorization_endpoint,
                token_endpoint,
                registration_endpoint,
                auth_methods,
                scope,
                require_iss,
                resource: advertised_resource,
            });
        }
    }
    // Never fall back to an unrelated root issuer after a resource advertised
    // its authorization_servers. Only those identities were searched above.
    Err(mismatch.or(unusable).unwrap_or_else(|| {
        error(
            "DISCOVERY",
            "no advertised authorization server supplied usable OAuth metadata",
        )
    }))
}

/// An explicit scope, including an empty one, takes precedence over discovery.
fn configured_scope(configuration: &McpOAuthConfig, metadata: &Metadata) -> Result<Option<String>> {
    configuration
        .scope
        .as_deref()
        .map_or_else(|| Ok(metadata.scope.clone()), scope_string)
}

/// Parameters an advertised authorization endpoint may not preset. Its own
/// `prompt` (`?prompt=select_account`) stands unless Pi sends one.
fn conflicting_authorization_parameter(name: &str, sends_prompt: bool) -> bool {
    match name {
        "response_type"
        | "client_id"
        | "redirect_uri"
        | "code_challenge"
        | "code_challenge_method"
        | "state"
        | "resource"
        | "scope" => true,
        "prompt" => sends_prompt,
        _ => false,
    }
}

fn authorization_prompt<'a>(
    configuration: &'a McpOAuthConfig,
    scope: Option<&str>,
) -> Option<&'a str> {
    match configuration.prompt.as_deref() {
        Some("") => None,
        Some(prompt) => Some(prompt),
        None if scope.is_some_and(|scope| {
            scope
                .split_whitespace()
                .any(|token| token == "offline_access")
        }) =>
        {
            Some("consent")
        }
        None => None,
    }
}

/// Bind only a loopback address. A registered redirect remains byte-for-byte
/// unchanged, and a fixed port never falls back to an unregistered random port.
/// The callback a configured client uses when it names no `redirectUri`:
/// OMP's `http://localhost:3000/callback`, with `callbackPort` and
/// `callbackPath` applied. A registered client was registered against one
/// fixed URI, which a generated port could never match.
fn registered_client_redirect(configuration: &McpOAuthConfig) -> Option<String> {
    if configuration.redirect_uri.is_some() || configuration.client_id.is_none() {
        return None;
    }
    Some(format!(
        "http://localhost:{}{}",
        configuration.callback_port.unwrap_or(3000),
        configuration
            .callback_path
            .as_deref()
            .unwrap_or("/callback")
    ))
}

fn bind_callback(configuration: &McpOAuthConfig) -> Result<(Vec<TcpListener>, String)> {
    configuration.validate_resolved().map_err(|_| {
        error(
            "CONFIG",
            "configured OAuth client or loopback callback settings are invalid",
        )
    })?;
    let fixed_redirect = configuration
        .redirect_uri
        .clone()
        .or_else(|| registered_client_redirect(configuration));
    let configured_redirect = fixed_redirect
        .as_deref()
        .map(Url::parse)
        .transpose()
        .map_err(|_| error("CONFIG", "configured OAuth callback is invalid"))?;
    let addresses = match configured_redirect.as_ref().and_then(Url::host) {
        Some(url::Host::Ipv4(address)) => vec![IpAddr::V4(address)],
        Some(url::Host::Ipv6(address)) => vec![IpAddr::V6(address)],
        // Pin localhost to numeric loopback addresses rather than consulting
        // a resolver or allowing a host-file mapping to change the bind target.
        // A browser may resolve it to either family, so claim both.
        Some(url::Host::Domain("localhost")) => vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ],
        None => vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        _ => {
            return Err(error(
                "CONFIG",
                "configured OAuth callback must use a loopback host",
            ));
        }
    };
    let port = configured_redirect
        .as_ref()
        .and_then(Url::port_or_known_default)
        .or(configuration.callback_port)
        .unwrap_or(0);
    let mut listeners = Vec::with_capacity(addresses.len());
    for address in addresses {
        match TcpListener::bind(SocketAddr::new(address, port)) {
            Ok(listener) => listeners.push(listener),
            // Another process on [::1] would receive a browser that resolves
            // localhost there. Any other failure means this host has no IPv6
            // loopback, so no browser can arrive that way either.
            Err(err)
                if address.is_ipv6()
                    && !listeners.is_empty()
                    && err.kind() != std::io::ErrorKind::AddrInUse => {}
            Err(_) => {
                return Err(error(
                    "CALLBACK",
                    "cannot bind the configured OAuth loopback callback; a fixed port may already be in use",
                ));
            }
        }
    }
    for listener in &listeners {
        listener
            .set_nonblocking(true)
            .map_err(|_| error("CALLBACK", "cannot configure the OAuth loopback callback"))?;
    }
    let redirect_uri = if let Some(redirect) = fixed_redirect {
        redirect
    } else {
        let address = listeners
            .first()
            .and_then(|listener| listener.local_addr().ok())
            .ok_or_else(|| error("CALLBACK", "cannot read the OAuth callback address"))?;
        let path = configuration
            .callback_path
            .as_deref()
            .unwrap_or("/oauth/callback");
        format!("http://127.0.0.1:{}{path}", address.port())
    };
    Ok((listeners, redirect_uri))
}

#[allow(clippy::too_many_lines)] // configured client, or one dynamic registration exchange
async fn register_client(
    metadata: &Metadata,
    configuration: &McpOAuthConfig,
    redirect_uri: &str,
    check: &Admission,
) -> Result<Credentials> {
    let scope = configured_scope(configuration, metadata)?;
    let (client_id, client_secret, auth_method) = if let Some(client_id) = &configuration.client_id
    {
        validate_string(client_id, 4096)?;
        let auth_method = if let Some(secret) = &configuration.client_secret {
            validate_string(secret, 16 * 1024)?;
            ["client_secret_post", "client_secret_basic"].into_iter()
                .find(|method| metadata.auth_methods.iter().any(|advertised| advertised == method))
                .ok_or_else(|| error("CLIENT_AUTH", "the server offers no supported authentication method for the configured client secret"))?
        } else {
            "none"
        };
        (
            client_id.clone(),
            configuration.client_secret.clone(),
            auth_method.to_string(),
        )
    } else {
        let endpoint = metadata.registration_endpoint.as_deref()
            .ok_or_else(|| error("CLIENT_ID_REQUIRED", "this server has no dynamic client registration; configure oauth.clientId or supply a public client ID"))?;
        let auth_method = ["none", "client_secret_basic", "client_secret_post"]
            .into_iter()
            .find(|method| {
                metadata
                    .auth_methods
                    .iter()
                    .any(|advertised| advertised == method)
            })
            .ok_or_else(|| {
                error(
                    "CLIENT_AUTH",
                    "the server offers no supported native-client authentication method",
                )
            })?;
        let mut registration = json!({
            "client_name": "Pi Rust",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": auth_method,
        });
        if let Some(scope) = &scope {
            registration["scope"] = Value::String(scope.clone());
        }
        check()?;
        let value = bounded(
            async {
                let client = crate::http::client::Client::new();
                let response = client
                    .post(endpoint)
                    .header("Accept", "application/json")
                    .json(&registration)
                    .map_err(|_| error("REGISTRATION", "cannot encode OAuth client registration"))?
                    .timeout(HTTP_TIMEOUT)
                    .send()
                    .await
                    .map_err(|_| error("REGISTRATION", "OAuth client registration failed"))?;
                if !matches!(response.status(), 200 | 201) {
                    return Err(error(
                        "REGISTRATION",
                        "the authorization server rejected native-client registration",
                    ));
                }
                let bytes = response.bytes_limited(BODY_LIMIT).await.map_err(|_| {
                    error(
                        "REGISTRATION",
                        "cannot read the bounded OAuth registration response",
                    )
                })?;
                serde_json::from_slice::<Value>(&bytes).map_err(|_| {
                    error(
                        "REGISTRATION",
                        "OAuth registration did not return valid JSON",
                    )
                })
            },
            HTTP_TIMEOUT,
        )
        .await?;
        let client_id = string_field(&value, "client_id")?;
        let client_secret = value
            .get("client_secret")
            .map(|_| string_field(&value, "client_secret"))
            .transpose()?;
        let returned_method = value
            .get("token_endpoint_auth_method")
            .map(|_| string_field(&value, "token_endpoint_auth_method"))
            .transpose()?
            .unwrap_or_else(|| auth_method.to_string());
        if !matches!(
            returned_method.as_str(),
            "none" | "client_secret_basic" | "client_secret_post"
        ) || (returned_method != "none" && client_secret.is_none())
        {
            return Err(error(
                "CLIENT_AUTH",
                "registration returned an unsupported client-authentication requirement",
            ));
        }
        (client_id, client_secret, returned_method)
    };
    Ok(Credentials {
        issuer: metadata.issuer.clone(),
        token_endpoint: metadata.token_endpoint.clone(),
        client_id,
        client_secret,
        auth_method,
        scope,
        access_token: String::new(),
        refresh_token: None,
        expires_at_ms: None,
        resource: metadata.resource.clone(),
    })
}

fn form_component(value: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("", value)
        .finish()
        .strip_prefix('=')
        .unwrap_or_default()
        .to_string()
}

async fn token_request(
    credentials: &Credentials,
    fields: &mut Vec<(String, String)>,
) -> Result<Value> {
    checked_url(&credentials.token_endpoint)?;
    validate_string(&credentials.client_id, 4096)?;
    fields.push(("client_id".to_string(), credentials.client_id.clone()));
    let authorization =
        match credentials.auth_method.as_str() {
            "none" => None,
            "client_secret_post" => {
                let secret = credentials.client_secret.as_deref().ok_or_else(|| {
                    error("CLIENT_AUTH", "registered OAuth client secret is missing")
                })?;
                fields.push(("client_secret".to_string(), secret.to_string()));
                None
            }
            "client_secret_basic" => {
                let secret = credentials.client_secret.as_deref().ok_or_else(|| {
                    error("CLIENT_AUTH", "registered OAuth client secret is missing")
                })?;
                Some(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(format!(
                        "{}:{}",
                        form_component(&credentials.client_id),
                        form_component(secret)
                    ))
                ))
            }
            _ => {
                return Err(error(
                    "CLIENT_AUTH",
                    "unsupported token endpoint authentication method",
                ));
            }
        };
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().map(|(name, value)| (name, value)))
        .finish();
    bounded(
        async {
            let client = crate::http::client::Client::new();
            let mut request = client
                .post(&credentials.token_endpoint)
                .header("Accept", "application/json")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(body.into_bytes())
                .timeout(HTTP_TIMEOUT);
            if let Some(authorization) = authorization {
                request = request
                    .try_header("Authorization", authorization)
                    .map_err(|_| {
                        error(
                            "CLIENT_AUTH",
                            "OAuth client authentication header is invalid",
                        )
                    })?;
            }
            let response = request
                .send()
                .await
                .map_err(|_| error("TOKEN", "OAuth token exchange failed"))?;
            if response.status() != 200 {
                return Err(error(
                    "REQUIRED",
                    "the authorization server rejected the token grant; use /mcp reauth",
                ));
            }
            let bytes = response
                .bytes_limited(BODY_LIMIT)
                .await
                .map_err(|_| error("TOKEN", "cannot read the bounded OAuth token response"))?;
            serde_json::from_slice::<Value>(&bytes)
                .map_err(|_| error("TOKEN", "OAuth token endpoint did not return valid JSON"))
        },
        HTTP_TIMEOUT,
    )
    .await
}

fn parse_tokens(value: &Value, mut credentials: Credentials) -> Result<Credentials> {
    let token_type = value
        .get("token_type")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            error(
                "TOKEN",
                "OAuth response did not include a bearer token type",
            )
        })?;
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(error(
            "TOKEN",
            "OAuth response used an unsupported token type",
        ));
    }
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| error("TOKEN", "OAuth response did not include an access token"))?;
    validate_token(access_token)?;
    credentials.access_token = access_token.to_string();
    if let Some(value) = value.get("refresh_token") {
        let token = value
            .as_str()
            .ok_or_else(|| error("TOKEN", "OAuth refresh token is invalid"))?;
        validate_string(token, 16 * 1024)?;
        credentials.refresh_token = Some(token.to_string());
    }
    let seconds = match value.get("expires_in") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                // Some servers send the RFC 6749 number as a decimal string.
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    error("TOKEN", "OAuth expiry must be a positive number of seconds")
                })?,
        ),
    };
    // A token without a stated lifetime would otherwise be sent until the
    // server refuses it, leaving the refresh token unused. Assume an hour, as
    // OMP does, whenever pi can refresh.
    let seconds = seconds.or_else(|| credentials.refresh_token.is_some().then_some(3600));
    credentials.expires_at_ms = seconds
        .map(|seconds| {
            i64::try_from(seconds)
                .ok()
                .and_then(|seconds| seconds.checked_mul(1000))
                .and_then(|duration| now_ms().checked_add(duration))
                .ok_or_else(|| error("TOKEN", "OAuth expiry exceeds the supported range"))
        })
        .transpose()?;
    if let Some(scope) = value.get("scope") {
        credentials.scope = scope_string(
            scope
                .as_str()
                .ok_or_else(|| error("TOKEN", "OAuth response scope is invalid"))?,
        )?;
    }
    validate_credentials(&credentials)?;
    Ok(credentials)
}

enum Callback {
    Ignore,
    Code(String),
    Denied,
}

fn parse_callback(
    request: &[u8],
    redirect_uri: &str,
    state: &str,
    issuer: &str,
    require_iss: bool,
) -> Callback {
    let Ok(request) = std::str::from_utf8(request) else {
        return Callback::Ignore;
    };
    let Some((head, _)) = request.split_once("\r\n\r\n") else {
        return Callback::Ignore;
    };
    let mut lines = head.split("\r\n");
    let Some(line) = lines.next() else {
        return Callback::Ignore;
    };
    let words = line.split_whitespace().collect::<Vec<_>>();
    if words.len() != 3 || words[0] != "GET" || !matches!(words[2], "HTTP/1.0" | "HTTP/1.1") {
        return Callback::Ignore;
    }
    let target = words[1];
    if !target.starts_with('/') || target.starts_with("//") || target.contains('#') {
        return Callback::Ignore;
    }
    let Ok(redirect) = Url::parse(redirect_uri) else {
        return Callback::Ignore;
    };
    let Ok(url) = redirect.join(target) else {
        return Callback::Ignore;
    };
    if url.origin() != redirect.origin() || url.path() != redirect.path() {
        return Callback::Ignore;
    }
    let expected_host = &redirect[url::Position::BeforeHost..url::Position::AfterPort];
    let mut hosts = lines
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"));
    let Some((_, host)) = hosts.next() else {
        return Callback::Ignore;
    };
    let host = host.trim();
    let default_port_host = format!("{expected_host}:80");
    let matches_host = host.eq_ignore_ascii_case(expected_host)
        || (redirect.port().is_none()
            && redirect.port_or_known_default() == Some(80)
            && host.eq_ignore_ascii_case(&default_port_host));
    if !matches_host || hosts.next().is_some() {
        return Callback::Ignore;
    }
    let mut parameters = HashMap::new();
    for (name, value) in url.query_pairs() {
        if parameters
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return Callback::Ignore;
        }
    }
    if parameters.get("state").map(String::as_str) != Some(state) {
        return Callback::Ignore;
    }
    match parameters.get("iss") {
        Some(value) => {
            if checked_url(value).ok() != checked_url(issuer).ok() {
                return Callback::Ignore;
            }
        }
        None if require_iss => return Callback::Ignore,
        None => {}
    }
    match (parameters.get("code"), parameters.get("error")) {
        (Some(code), None)
            if !code.is_empty() && code.len() <= 4096 && !code.chars().any(char::is_control) =>
        {
            Callback::Code(code.clone())
        }
        (None, Some(_)) => Callback::Denied,
        _ => Callback::Ignore,
    }
}

fn reply_callback(stream: &mut TcpStream, accepted: bool) {
    let (status, body) = if accepted {
        ("200 OK", "Authorization received. You may return to Pi.")
    } else {
        (
            "400 Bad Request",
            "This request is not a valid authorization callback.",
        )
    };
    // Never reflect request fields, authorization codes, state, or provider
    // diagnostics into the browser page.
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes());
}

async fn await_callback(
    listeners: Vec<TcpListener>,
    redirect_uri: &str,
    state: &str,
    issuer: &str,
    require_iss: bool,
    check: &Admission,
) -> Result<String> {
    let deadline = Instant::now() + FLOW_TIMEOUT;
    loop {
        check()?;
        if Instant::now() >= deadline {
            return Err(error(
                "TIMEOUT",
                "the OAuth browser callback did not arrive before its deadline",
            ));
        }
        let accepted = listeners
            .iter()
            .find_map(|listener| match listener.accept() {
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    None
                }
                result => Some(result),
            });
        let (mut stream, peer) = match accepted {
            Some(Ok(pair)) => pair,
            None => {
                pause(Duration::from_millis(25)).await;
                continue;
            }
            Some(Err(_)) => {
                return Err(error(
                    "CALLBACK",
                    "cannot accept the OAuth loopback callback",
                ));
            }
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        stream
            .set_nonblocking(true)
            .map_err(|_| error("CALLBACK", "cannot configure the OAuth callback connection"))?;
        let read_deadline = Instant::now() + Duration::from_secs(2);
        let mut request = Vec::with_capacity(2048);
        let mut chunk = [0_u8; 2048];
        while request.len() < 8192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
            check()?;
            if Instant::now() >= read_deadline {
                break;
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => request.extend_from_slice(&chunk[..count]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    pause(Duration::from_millis(10)).await;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        match parse_callback(&request, redirect_uri, state, issuer, require_iss) {
            Callback::Code(code) => {
                reply_callback(&mut stream, true);
                return Ok(code);
            }
            Callback::Denied => {
                reply_callback(&mut stream, true);
                return Err(error(
                    "DENIED",
                    "the authorization server or user declined this MCP login",
                ));
            }
            Callback::Ignore => reply_callback(&mut stream, false),
        }
    }
}

#[cfg(test)]
pub mod configured_tests {
    use super::*;

    #[derive(Clone)]
    pub struct CapturedRequest {
        pub(crate) method: String,
        pub(crate) target: String,
        pub(crate) headers: HashMap<String, String>,
        pub(crate) body: Vec<u8>,
    }

    impl CapturedRequest {
        fn form(&self) -> HashMap<String, String> {
            url::form_urlencoded::parse(&self.body)
                .into_owned()
                .collect()
        }
    }

    struct OAuthCallbackPortLockGuard(Option<std::sync::MutexGuard<'static, ()>>);

    impl Drop for OAuthCallbackPortLockGuard {
        fn drop(&mut self) {
            OAUTH_CALLBACK_LOCK_DEPTH.with(|depth| {
                depth.set(depth.get().saturating_sub(1));
            });
        }
    }

    thread_local! {
        static OAUTH_CALLBACK_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn oauth_callback_port_lock() -> OAuthCallbackPortLockGuard {
        static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
        let current_depth = OAUTH_CALLBACK_LOCK_DEPTH.with(std::cell::Cell::get);
        if current_depth > 0 {
            OAUTH_CALLBACK_LOCK_DEPTH.with(|depth| depth.set(current_depth + 1));
            return OAuthCallbackPortLockGuard(None);
        }
        let guard = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        OAUTH_CALLBACK_LOCK_DEPTH.with(|depth| depth.set(1));
        OAuthCallbackPortLockGuard(Some(guard))
    }

    fn reserve_localhost_ipv4_listener() -> (TcpListener, u16) {
        for _ in 0..64 {
            let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .expect("reserve IPv4 OAuth callback port");
            let port = ipv4.local_addr().expect("reserved IPv4 address").port();
            match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
                Ok(_ipv6) => return (ipv4, port),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(_) => return (ipv4, port),
            }
        }
        panic!("could not reserve a free loopback OAuth callback port on IPv4/IPv6");
    }

    fn reserve_localhost_ipv6_listener() -> Option<(TcpListener, u16)> {
        for _ in 0..64 {
            let Ok(ipv6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
                return None;
            };
            let port = ipv6.local_addr().expect("occupied address").port();
            match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                Ok(_ipv4) => return Some((ipv6, port)),
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(err) => panic!("reserve IPv4 companion port: {err}"),
            }
        }
        panic!("could not reserve a free loopback OAuth callback port on IPv6/IPv4");
    }

    /// Reserve an ephemeral loopback port currently free on IPv4 and (when
    /// supported) IPv6 so configured-client OAuth tests never collide with
    /// fixed port 3000 or another listener on the host.
    pub fn reserve_localhost_callback_port() -> u16 {
        let (_listener, port) = reserve_localhost_ipv4_listener();
        port
    }

    pub struct OAuthFixture {
        pub(crate) origin: String,
        methods: Vec<String>,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
        failures: Arc<Mutex<Vec<String>>>,
        stopping: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        _callback_port_lock: OAuthCallbackPortLockGuard,
    }

    impl OAuthFixture {
        fn start(methods: &[&str]) -> Self {
            Self::serve(methods, fixture_response)
        }

        /// `respond(origin, methods, request)` writes the whole HTTP response.
        pub(crate) fn serve(
            methods: &[&str],
            respond: impl Fn(&str, &[String], &CapturedRequest) -> String + Send + 'static,
        ) -> Self {
            let callback_port_lock = oauth_callback_port_lock();
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("OAuth fixture listener");
            listener.set_nonblocking(true).expect("nonblocking fixture");
            let origin = format!("http://{}", listener.local_addr().expect("fixture address"));
            let methods: Vec<String> = methods.iter().map(|value| (*value).to_string()).collect();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let failures = Arc::new(Mutex::new(Vec::new()));
            let stopping = Arc::new(AtomicBool::new(false));
            let captured = Arc::clone(&requests);
            let failed = Arc::clone(&failures);
            let stopped = Arc::clone(&stopping);
            let base = origin.clone();
            let advertised = methods.clone();
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => match read_fixture_request(&mut stream, &stopped) {
                            Ok(request) => {
                                let response = respond(&base, &advertised, &request);
                                captured.lock().expect("request capture").push(request);
                                if let Err(err) = stream.write_all(response.as_bytes()) {
                                    failed
                                        .lock()
                                        .expect("failure capture")
                                        .push(err.to_string());
                                }
                            }
                            Err(err) if !stopped.load(Ordering::Acquire) => {
                                failed.lock().expect("failure capture").push(err);
                            }
                            Err(_) => {}
                        },
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => {
                            failed
                                .lock()
                                .expect("failure capture")
                                .push(err.to_string());
                            break;
                        }
                    }
                }
            });
            Self {
                origin,
                methods,
                requests,
                failures,
                stopping,
                thread: Some(thread),
                _callback_port_lock: callback_port_lock,
            }
        }

        pub(crate) fn resource(&self) -> String {
            format!("{}/mcp", self.origin)
        }

        fn metadata(&self) -> Metadata {
            Metadata {
                issuer: format!("{}/", self.origin),
                authorization_endpoint: format!("{}/authorize", self.origin),
                token_endpoint: format!("{}/token", self.origin),
                registration_endpoint: Some(format!("{}/register", self.origin)),
                auth_methods: self.methods.clone(),
                scope: Some("metadata.read offline_access".to_string()),
                require_iss: true,
                resource: None,
            }
        }

        pub(crate) fn captured(&self) -> Vec<CapturedRequest> {
            let failures = self.failures.lock().expect("failure capture");
            assert!(failures.is_empty(), "fixture failures: {failures:?}");
            drop(failures);
            self.requests.lock().expect("request capture").clone()
        }
    }

    impl Drop for OAuthFixture {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn read_fixture_request(
        stream: &mut TcpStream,
        stopping: &AtomicBool,
    ) -> std::result::Result<CapturedRequest, String> {
        stream
            .set_nonblocking(false)
            .map_err(|err| err.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|err| err.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(1)))
            .map_err(|err| err.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 2048];
        while !stopping.load(Ordering::Acquire) && Instant::now() < deadline {
            match stream.read(&mut chunk) {
                Ok(0) => return Err("fixture request ended early".to_string()),
                Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err.to_string()),
            }
            if bytes.len() > BODY_LIMIT {
                return Err("fixture request exceeded its limit".to_string());
            }
            let Some(head_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let head = std::str::from_utf8(&bytes[..head_end])
                .map_err(|_| "fixture request headers are not UTF-8".to_string())?;
            let mut lines = head.lines();
            let first = lines
                .next()
                .ok_or_else(|| "missing request line".to_string())?;
            let words: Vec<_> = first.split_whitespace().collect();
            if words.len() != 3 {
                return Err("invalid fixture request line".to_string());
            }
            let headers: HashMap<String, String> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
                .collect();
            let length = headers
                .get("content-length")
                .map_or(Ok(0), |value| value.parse::<usize>())
                .map_err(|_| "invalid fixture content length".to_string())?;
            if length > BODY_LIMIT {
                return Err("fixture request body exceeded its limit".to_string());
            }
            let body_start = head_end + 4;
            if bytes.len() < body_start + length {
                continue;
            }
            return Ok(CapturedRequest {
                method: words[0].to_string(),
                target: words[1].to_string(),
                headers,
                body: bytes[body_start..body_start + length].to_vec(),
            });
        }
        Err("fixture request deadline elapsed or fixture stopped".to_string())
    }

    pub fn fixture_response(origin: &str, methods: &[String], request: &CapturedRequest) -> String {
        let (status, extra, body) = match (request.method.as_str(), request.target.as_str()) {
            ("GET", "/mcp") => (
                "401 Unauthorized",
                format!(
                    "WWW-Authenticate: Bearer resource_metadata=\"{origin}/resource\", scope=\"metadata.read offline_access\"\r\n"
                ),
                json!({"error": "login_required"}),
            ),
            ("GET", "/resource") => (
                "200 OK",
                String::new(),
                json!({
                    "resource": format!("{origin}/mcp"),
                    "authorization_servers": [format!("{origin}/")]
                }),
            ),
            ("GET", "/.well-known/oauth-authorization-server") => (
                "200 OK",
                String::new(),
                json!({
                    "issuer": format!("{origin}/"),
                    "authorization_endpoint": format!("{origin}/authorize"),
                    "token_endpoint": format!("{origin}/token"),
                    "registration_endpoint": format!("{origin}/register"),
                    "token_endpoint_auth_methods_supported": methods,
                    "code_challenge_methods_supported": ["S256"],
                    "response_types_supported": ["code"],
                    "authorization_response_iss_parameter_supported": true
                }),
            ),
            ("POST", "/register") => (
                "201 Created",
                String::new(),
                json!({
                    "client_id": "dynamically-registered-client",
                    "token_endpoint_auth_method": "none"
                }),
            ),
            ("POST", "/token") => {
                if request.form().get("grant_type").map(String::as_str) == Some("refresh_token") {
                    (
                        "200 OK",
                        String::new(),
                        json!({
                            "access_token": "refreshed-access",
                            "token_type": "Bearer",
                            "refresh_token": "rotated-refresh",
                            "expires_in": 3600
                        }),
                    )
                } else {
                    (
                        "200 OK",
                        String::new(),
                        json!({
                            "access_token": "first-access",
                            "token_type": "Bearer",
                            "refresh_token": "first-refresh",
                            "expires_in": 1
                        }),
                    )
                }
            }
            _ => (
                "404 Not Found",
                String::new(),
                json!({"error": "unexpected_request"}),
            ),
        };
        http_response(status, &extra, "application/json", &body.to_string())
    }

    pub fn http_response(status: &str, extra: &str, content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
            body.len(),
        )
    }

    fn discovered(fixture: &OAuthFixture, path: &str) -> Result<Metadata> {
        run(discover(&format!("{}{path}", fixture.origin), &admit()))
    }

    fn targets(fixture: &OAuthFixture) -> Vec<String> {
        fixture
            .captured()
            .into_iter()
            .map(|request| request.target)
            .collect()
    }

    /// A server whose resource metadata names its origin, behind a gateway
    /// that refuses or answers with a page for the first issuer locations.
    fn origin_resource_response(
        origin: &str,
        methods: &[String],
        request: &CapturedRequest,
    ) -> String {
        let issuer = format!("{origin}/tenant");
        let document = json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "token_endpoint_auth_methods_supported": methods,
            "code_challenge_methods_supported": ["S256"],
        });
        match request.target.as_str() {
            "/resource" => http_response(
                "200 OK",
                "",
                "application/json",
                &json!({"resource": origin, "authorization_servers": [issuer]}).to_string(),
            ),
            "/.well-known/oauth-authorization-server/tenant" => {
                http_response("500 Internal Server Error", "", "text/plain", "upstream")
            }
            "/.well-known/openid-configuration/tenant" => {
                http_response("200 OK", "", "text/html", "<html>sign in</html>")
            }
            "/tenant/.well-known/oauth-authorization-server" => {
                http_response("200 OK", "", "application/json", &document.to_string())
            }
            _ => fixture_response(origin, methods, request),
        }
    }

    fn run<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("OAuth test runtime");
        let owner = AgentCx::from_cx(runtime.request_cx_with_budget(asupersync::Budget::new()));
        runtime.block_on(owner.with_current(bounded(operation, Duration::from_secs(15))))
    }

    fn admit() -> Admission {
        Arc::new(|| Ok(()))
    }

    pub fn browser_callback(
        captured: Arc<Mutex<Vec<Url>>>,
        issuer: String,
    ) -> Arc<dyn Fn(&str) + Send + Sync> {
        Arc::new(move |authorization| {
            let authorization = Url::parse(authorization).expect("authorization URL");
            let parameters: HashMap<String, String> =
                authorization.query_pairs().into_owned().collect();
            let mut callback =
                Url::parse(parameters.get("redirect_uri").expect("registered redirect"))
                    .expect("callback URL");
            callback
                .query_pairs_mut()
                .append_pair("code", "fixture-code")
                .append_pair("state", parameters.get("state").expect("state"))
                .append_pair("iss", &issuer);
            let address = match callback.host().expect("callback host") {
                url::Host::Ipv4(address) => IpAddr::V4(address),
                url::Host::Ipv6(address) => IpAddr::V6(address),
                url::Host::Domain("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
                url::Host::Domain(_) => panic!("callback must remain loopback"),
            };
            let address = SocketAddr::new(
                address,
                callback.port_or_known_default().expect("callback port"),
            );
            let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))
                .expect("connect browser callback");
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .expect("bounded browser callback");
            let host = &callback[url::Position::BeforeHost..url::Position::AfterPort];
            let target = &callback[url::Position::BeforePath..];
            let request =
                format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
            captured
                .lock()
                .expect("browser capture")
                .push(authorization);
            // The login future begins accepting after this synchronous callback
            // returns. Write the request without waiting here for its response.
            stream
                .write_all(request.as_bytes())
                .expect("browser request");
        })
    }

    #[test]
    fn an_endpoint_prompt_conflicts_only_when_pi_sends_one() {
        for (name, sends_prompt, conflicts) in [
            ("prompt", false, false),
            ("prompt", true, true),
            ("client_id", false, true),
            ("redirect_uri", false, true),
            ("state", false, true),
            ("resource", false, true),
            ("scope", false, true),
            ("tenant", true, false),
        ] {
            assert_eq!(
                conflicting_authorization_parameter(name, sends_prompt),
                conflicts,
                "{name} (pi sends prompt: {sends_prompt})"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // one login, code exchange and refresh transcript
    fn configured_client_login_bypasses_registration_and_refreshes_with_its_secret() {
        let fixture = OAuthFixture::start(&["client_secret_basic", "client_secret_post"]);
        let temp = tempfile::tempdir().expect("credential directory");
        let binding = AuthBinding::new(temp.path(), "configured", &fixture.resource())
            .expect("configured auth binding");
        let port = reserve_localhost_callback_port();
        let redirect = format!("http://localhost:{port}/registered%20callback");
        let options = McpOAuthConfig {
            client_id: Some("configured-client".to_string()),
            client_secret: Some("secret:+/& with space".to_string()),
            scope: Some("configured.write offline_access".to_string()),
            redirect_uri: Some(redirect.clone()),
            callback_port: Some(port),
            callback_path: Some("/registered%20callback".to_string()),
            prompt: Some("select_account".to_string()),
        };
        let browser = Arc::new(Mutex::new(Vec::new()));
        let callback = browser_callback(Arc::clone(&browser), fixture.metadata().issuer);
        let before = run(async {
            binding.reauthenticate(options, callback, admit()).await?;
            let before = binding.read().await?.expect("persisted login");
            let credentials = before.credentials.as_ref().expect("configured credentials");
            assert_eq!(credentials.access_token, "first-access");
            assert_eq!(credentials.client_id, "configured-client");
            assert_eq!(
                credentials.client_secret.as_deref(),
                Some("secret:+/& with space")
            );
            assert_eq!(credentials.auth_method, "client_secret_post");
            assert_eq!(
                binding.authorization_header(true).await?.as_deref(),
                Some("Bearer refreshed-access")
            );
            Ok(before)
        })
        .expect("configured login and refresh");
        let browser = browser.lock().expect("browser capture");
        assert_eq!(browser.len(), 1);
        let authorization = &browser[0];
        assert_eq!(authorization.path(), "/authorize");
        let parameters: HashMap<String, String> =
            authorization.query_pairs().into_owned().collect();
        drop(browser);
        assert_eq!(
            parameters.get("client_id").map(String::as_str),
            Some("configured-client")
        );
        assert_eq!(parameters.get("redirect_uri"), Some(&redirect));
        assert_eq!(
            parameters.get("scope").map(String::as_str),
            Some("configured.write offline_access")
        );
        assert_eq!(
            parameters.get("prompt").map(String::as_str),
            Some("select_account")
        );
        assert_eq!(parameters.get("resource"), Some(&fixture.resource()));
        assert_eq!(
            parameters.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(!parameters.contains_key("client_secret"));
        assert!(
            !parameters
                .values()
                .any(|value| value == "secret:+/& with space")
        );

        let requests = fixture.captured();
        assert!(!requests.iter().any(|request| request.target == "/register"));
        let tokens: Vec<_> = requests
            .iter()
            .filter(|request| request.target == "/token")
            .collect();
        assert_eq!(tokens.len(), 2);
        let exchanged = tokens[0].form();
        assert_eq!(
            exchanged.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(
            exchanged.get("code").map(String::as_str),
            Some("fixture-code")
        );
        assert_eq!(exchanged.get("redirect_uri"), Some(&redirect));
        assert_eq!(
            exchanged.get("client_id").map(String::as_str),
            Some("configured-client")
        );
        assert_eq!(
            exchanged.get("client_secret").map(String::as_str),
            Some("secret:+/& with space")
        );
        assert!(!tokens[0].headers.contains_key("authorization"));
        let verifier = exchanged.get("code_verifier").expect("PKCE verifier");
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(sha2::Sha256::digest(verifier.as_bytes()));
        assert_eq!(parameters.get("code_challenge"), Some(&challenge));
        let refreshed = tokens[1].form();
        assert_eq!(
            refreshed.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            refreshed.get("refresh_token").map(String::as_str),
            Some("first-refresh")
        );
        assert_eq!(
            refreshed.get("client_secret").map(String::as_str),
            Some("secret:+/& with space")
        );
        assert_eq!(refreshed.get("client_id"), exchanged.get("client_id"));
        assert!(!tokens[1].headers.contains_key("authorization"));
        let after = binding
            .read_sync()
            .expect("credential store")
            .expect("refreshed login");
        assert_eq!(after.epoch, before.epoch);
        assert_ne!(after.revision, before.revision);
        let credentials = after.credentials.expect("refreshed credentials");
        assert_eq!(
            credentials.client_secret.as_deref(),
            Some("secret:+/& with space")
        );
        assert_eq!(
            credentials.refresh_token.as_deref(),
            Some("rotated-refresh")
        );
        assert_eq!(credentials.auth_method, "client_secret_post");
    }

    #[test]
    fn authorization_url_honors_scope_and_prompt_omission_and_defaults() {
        for (scope, prompt, expected_scope, expected_prompt) in [
            (
                Some("configured.read offline_access"),
                None,
                Some("configured.read offline_access"),
                Some("consent"),
            ),
            (
                Some("configured.read offline_access"),
                Some(""),
                Some("configured.read offline_access"),
                None,
            ),
            (Some(""), None, None, None),
            (
                None,
                None,
                Some("metadata.read offline_access"),
                Some("consent"),
            ),
        ] {
            let fixture = OAuthFixture::start(&["none"]);
            let temp = tempfile::tempdir().expect("credential directory");
            let binding = AuthBinding::new(temp.path(), "prompt-options", &fixture.resource())
                .expect("public client binding");
            let browser = Arc::new(Mutex::new(Vec::new()));
            let callback = browser_callback(Arc::clone(&browser), fixture.metadata().issuer);
            let port = reserve_localhost_callback_port();
            let options = McpOAuthConfig {
                client_id: Some("public-configured-client".to_string()),
                scope: scope.map(str::to_string),
                prompt: prompt.map(str::to_string),
                callback_port: Some(port),
                callback_path: Some("/selected-callback".to_string()),
                ..McpOAuthConfig::default()
            };
            run(binding.reauthenticate(options, callback, admit())).expect("public login");
            let browser = browser.lock().expect("browser capture");
            assert_eq!(browser.len(), 1);
            let parameters: HashMap<String, String> =
                browser[0].query_pairs().into_owned().collect();
            drop(browser);
            assert_eq!(parameters.get("scope").map(String::as_str), expected_scope);
            assert_eq!(
                parameters.get("prompt").map(String::as_str),
                expected_prompt
            );
            assert_eq!(
                parameters.get("redirect_uri").map(String::as_str),
                Some(format!("http://localhost:{port}/selected-callback").as_str())
            );
            let requests = fixture.captured();
            assert!(!requests.iter().any(|request| request.target == "/register"));
            let token = requests
                .iter()
                .find(|request| request.target == "/token")
                .expect("code exchange");
            assert!(!token.form().contains_key("client_secret"));
            assert!(!token.headers.contains_key("authorization"));
        }
    }

    #[test]
    fn dynamic_registration_receives_configured_scope_and_explicit_omission() {
        let fixture = OAuthFixture::start(&["none"]);
        let metadata = fixture.metadata();
        let check = admit();
        for (scope, expected) in [
            (
                Some("registered.read offline_access"),
                Some("registered.read offline_access"),
            ),
            (Some(""), None),
            (None, Some("metadata.read offline_access")),
        ] {
            let options = McpOAuthConfig {
                scope: scope.map(str::to_string),
                ..McpOAuthConfig::default()
            };
            let credentials = run(register_client(
                &metadata,
                &options,
                "http://127.0.0.1:43121/registered",
                &check,
            ))
            .expect("dynamic registration");
            assert_eq!(credentials.client_id, "dynamically-registered-client");
            assert_eq!(credentials.scope.as_deref(), expected);
            assert!(credentials.client_secret.is_none());
        }
        let requests = fixture.captured();
        assert_eq!(requests.len(), 3);
        for (request, expected) in requests.iter().zip([
            Some("registered.read offline_access"),
            None,
            Some("metadata.read offline_access"),
        ]) {
            assert_eq!(request.method, "POST");
            assert_eq!(request.target, "/register");
            let body: Value = serde_json::from_slice(&request.body).expect("registration JSON");
            assert_eq!(body.get("scope").and_then(Value::as_str), expected);
            assert_eq!(
                body["redirect_uris"],
                json!(["http://127.0.0.1:43121/registered"])
            );
            assert_eq!(body["token_endpoint_auth_method"], "none");
            assert!(body.get("client_secret").is_none());
        }
    }

    #[test]
    fn configured_secret_uses_basic_when_post_is_not_advertised() {
        let fixture = OAuthFixture::start(&["client_secret_basic"]);
        let metadata = fixture.metadata();
        let options = McpOAuthConfig {
            client_id: Some("client:with space".to_string()),
            client_secret: Some("secret:+/ with space".to_string()),
            ..McpOAuthConfig::default()
        };
        let check = admit();
        let credentials = run(register_client(
            &metadata,
            &options,
            "http://127.0.0.1:43121/callback",
            &check,
        ))
        .expect("configured Basic client");
        assert_eq!(credentials.auth_method, "client_secret_basic");
        assert!(
            fixture.captured().is_empty(),
            "configured clients bypass DCR"
        );
        let mut fields = vec![
            ("grant_type".to_string(), "refresh_token".to_string()),
            ("refresh_token".to_string(), "basic-refresh".to_string()),
            ("resource".to_string(), fixture.resource()),
        ];
        run(token_request(&credentials, &mut fields)).expect("Basic-authenticated token grant");
        let requests = fixture.captured();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/token");
        let form = requests[0].form();
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("client:with space")
        );
        assert!(!form.contains_key("client_secret"));
        let authorization = requests[0]
            .headers
            .get("authorization")
            .expect("Basic header");
        let encoded = authorization.strip_prefix("Basic ").expect("Basic scheme");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64 client authentication");
        assert_eq!(
            String::from_utf8(decoded).expect("form-encoded Basic credentials"),
            "client%3Awith+space:secret%3A%2B%2F+with+space"
        );
    }

    #[test]
    fn unsupported_configured_and_dynamic_client_authentication_fails_before_network() {
        let fixture = OAuthFixture::start(&["private_key_jwt"]);
        let options = McpOAuthConfig {
            client_id: Some("configured-client".to_string()),
            client_secret: Some("configured-secret".to_string()),
            ..McpOAuthConfig::default()
        };
        let check = admit();
        for methods in [vec!["private_key_jwt"], vec!["none"], Vec::new()] {
            let mut metadata = fixture.metadata();
            metadata.auth_methods = methods.into_iter().map(str::to_string).collect();
            let error = run(register_client(
                &metadata,
                &options,
                "http://127.0.0.1:43121/callback",
                &check,
            ))
            .err()
            .expect("unsupported configured authentication");
            assert!(error.to_string().contains("MCP_AUTH_CLIENT_AUTH"));
            assert!(!error.to_string().contains("configured-secret"));
        }
        let metadata = fixture.metadata();
        let error = run(register_client(
            &metadata,
            &McpOAuthConfig::default(),
            "http://127.0.0.1:43121/callback",
            &check,
        ))
        .err()
        .expect("unsupported dynamic authentication");
        assert!(error.to_string().contains("MCP_AUTH_CLIENT_AUTH"));
        assert!(fixture.captured().is_empty());
    }

    #[test]
    fn callback_host_checks_cover_localhost_ipv6_and_default_http_port() {
        for (redirect, host) in [
            ("http://localhost:43121/callback", "LOCALHOST:43121"),
            ("http://[::1]:43121/callback", "[::1]:43121"),
            ("http://localhost/callback", "localhost"),
            ("http://localhost/callback", "localhost:80"),
            ("http://localhost:80/callback", "localhost"),
            ("http://localhost:80/callback", "localhost:80"),
            ("http://[::1]/callback", "[::1]"),
            ("http://[::1]:80/callback", "[::1]:80"),
            ("http://127.0.0.1:80/callback", "127.0.0.1"),
            ("http://127.0.0.1/callback", "127.0.0.1:80"),
        ] {
            let request = format!(
                "GET /callback?code=approved&state=random HTTP/1.1\r\nHost: {host}\r\n\r\n"
            );
            assert!(
                matches!(
                    parse_callback(
                        request.as_bytes(),
                        redirect,
                        "random",
                        "https://issuer.example/",
                        false,
                    ),
                    Callback::Code(code) if code == "approved"
                ),
                "{redirect} with Host {host}"
            );
            let duplicate = request.replace("\r\n\r\n", "\r\nHost: attacker.example\r\n\r\n");
            assert!(matches!(
                parse_callback(
                    duplicate.as_bytes(),
                    redirect,
                    "random",
                    "https://issuer.example/",
                    false,
                ),
                Callback::Ignore
            ));
        }
        for (redirect, host) in [
            ("http://localhost:43121/callback", "127.0.0.1:43121"),
            ("http://[::1]:43121/callback", "::1:43121"),
            ("http://localhost:43121/callback", "localhost:43122"),
            ("http://localhost:80/callback", "localhost:81"),
            ("http://localhost/callback", "localhost.attacker.example"),
        ] {
            let request = format!(
                "GET /callback?code=approved&state=random HTTP/1.1\r\nHost: {host}\r\n\r\n"
            );
            assert!(matches!(
                parse_callback(
                    request.as_bytes(),
                    redirect,
                    "random",
                    "https://issuer.example/",
                    false,
                ),
                Callback::Ignore
            ));
        }
    }

    #[test]
    fn occupied_callback_port_never_falls_back_to_an_unregistered_port() {
        let _lock = oauth_callback_port_lock();
        let mut last_result = None;
        for _ in 0..16 {
            let (occupied, port) = reserve_localhost_ipv4_listener();
            let port_options = McpOAuthConfig {
                callback_port: Some(port),
                callback_path: Some("/registered%20callback".to_string()),
                ..McpOAuthConfig::default()
            };
            let redirect_options = McpOAuthConfig {
                redirect_uri: Some(format!("http://localhost:{port}/registered%20callback")),
                ..McpOAuthConfig::default()
            };
            for options in [&port_options, &redirect_options] {
                let error = bind_callback(options).expect_err("fixed port must remain fixed");
                assert!(error.to_string().contains("MCP_AUTH_CALLBACK"));
            }
            drop(occupied);
            // Retry with a fresh ephemeral port if an unrelated parallel test
            // claimed `port` between `drop(occupied)` and `bind_callback`.
            match bind_callback(&redirect_options) {
                Ok((listeners, registered)) => {
                    last_result = Some(Ok((
                        port,
                        redirect_options.redirect_uri.unwrap_or_default(),
                        listeners,
                        registered,
                    )));
                    break;
                }
                Err(err) => {
                    last_result = Some(Err(err));
                }
            }
        }
        let (port, redirect, listeners, registered) = last_result
            .expect("at least one loopback callback bind attempt")
            .expect("released registered port");
        assert_eq!(registered, redirect);
        assert_eq!(
            listeners
                .first()
                .and_then(|listener| listener.local_addr().ok()),
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
        );
        drop(listeners);
        let options = McpOAuthConfig {
            callback_path: Some("/custom-callback".to_string()),
            ..McpOAuthConfig::default()
        };
        let (listeners, generated) = bind_callback(&options).expect("ephemeral callback");
        let ports: Vec<u16> = listeners
            .iter()
            .map(|listener| listener.local_addr().expect("ephemeral address").port())
            .collect();
        assert_eq!(
            ports.len(),
            1,
            "a generated callback binds IPv4 loopback alone"
        );
        assert_eq!(
            generated,
            format!(
                "http://127.0.0.1:{}/custom-callback",
                ports.first().copied().unwrap_or_default()
            )
        );
    }

    #[test]
    fn a_configured_client_without_a_redirect_uses_omps_callback() {
        let client = McpOAuthConfig {
            client_id: Some("registered-client".to_string()),
            ..McpOAuthConfig::default()
        };
        assert_eq!(
            registered_client_redirect(&client).as_deref(),
            Some("http://localhost:3000/callback")
        );
        let overridden = McpOAuthConfig {
            callback_port: Some(43121),
            callback_path: Some("/registered".to_string()),
            ..client.clone()
        };
        assert_eq!(
            registered_client_redirect(&overridden).as_deref(),
            Some("http://localhost:43121/registered")
        );
        // An explicit redirect stands, and dynamic registration still binds
        // whatever port is free because it registers the one it binds.
        for options in [
            McpOAuthConfig {
                redirect_uri: Some("http://127.0.0.1:43121/cb".to_string()),
                ..client
            },
            McpOAuthConfig {
                callback_port: Some(43121),
                ..McpOAuthConfig::default()
            },
        ] {
            assert_eq!(registered_client_redirect(&options), None);
        }
    }

    #[test]
    fn a_localhost_callback_also_receives_a_browser_on_ipv6_loopback() {
        let _lock = oauth_callback_port_lock();
        let mut last_result = None;
        for _ in 0..16 {
            let Some((occupied, port)) = reserve_localhost_ipv6_listener() else {
                if last_result.is_none() {
                    return; // This host has no IPv6 loopback for a browser to use.
                }
                break;
            };
            let options = McpOAuthConfig {
                redirect_uri: Some(format!("http://localhost:{port}/callback")),
                ..McpOAuthConfig::default()
            };
            // A browser that resolves localhost to ::1 would reach that process.
            let error = bind_callback(&options).expect_err("[::1] belongs to another listener");
            assert_eq!(
                error.to_string().matches("[MCP_AUTH_CALLBACK]").count(),
                1,
                "{error}"
            );
            drop(occupied);
            // Retry with a fresh ephemeral port if an unrelated parallel test
            // claimed `port` between `drop(occupied)` and `bind_callback`.
            match bind_callback(&options) {
                Ok((listeners, _)) => {
                    last_result = Some(Ok((
                        port,
                        options.redirect_uri.unwrap_or_default(),
                        listeners,
                    )));
                    break;
                }
                Err(err) => {
                    last_result = Some(Err(err));
                }
            }
        }
        let (port, redirect, listeners) = last_result
            .expect("at least one loopback callback bind attempt")
            .expect("both loopback families");
        let addresses: Vec<SocketAddr> = listeners
            .iter()
            .map(|listener| listener.local_addr().expect("callback address"))
            .collect();
        assert_eq!(
            addresses,
            [
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            ]
        );
        let browser = std::thread::spawn(move || {
            let mut stream =
                TcpStream::connect((Ipv6Addr::LOCALHOST, port)).expect("connect over ::1");
            write!(
                stream,
                "GET /callback?code=approved&state=random HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"
            )
            .expect("browser request");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        });
        let code = run(await_callback(
            listeners,
            &redirect,
            "random",
            "https://issuer.example/",
            false,
            &admit(),
        ))
        .expect("callback over ::1");
        assert_eq!(code, "approved");
        let response = browser.join().expect("browser thread");
        assert_eq!(response.lines().next(), Some("HTTP/1.1 200 OK"));
    }

    #[test]
    fn an_origin_wide_resource_is_requested_on_login_and_refresh() {
        let fixture = OAuthFixture::serve(&["none"], origin_resource_response);
        let temp = tempfile::tempdir().expect("credential directory");
        let binding = AuthBinding::new(temp.path(), "origin", &fixture.resource())
            .expect("origin auth binding");
        let issuer = format!("{}/tenant", fixture.origin);
        let browser = Arc::new(Mutex::new(Vec::new()));
        let callback = browser_callback(Arc::clone(&browser), issuer.clone());
        let persisted = run(async {
            binding
                .reauthenticate(McpOAuthConfig::default(), callback, admit())
                .await?;
            assert_eq!(
                binding.authorization_header(true).await?.as_deref(),
                Some("Bearer refreshed-access")
            );
            binding.read().await
        })
        .expect("login and refresh")
        .expect("persisted login");
        let advertised = format!("{}/", fixture.origin);
        assert_eq!(persisted.resource, fixture.resource());
        let credentials = persisted.credentials.expect("persisted credentials");
        assert_eq!(credentials.issuer, issuer);
        assert_eq!(credentials.resource.as_deref(), Some(advertised.as_str()));
        let authorization = browser.lock().expect("browser capture")[0].clone();
        assert_eq!(authorization.path(), "/tenant/authorize");
        let parameters: HashMap<String, String> =
            authorization.query_pairs().into_owned().collect();
        assert_eq!(parameters.get("resource"), Some(&advertised));
        let requests = fixture.captured();
        let probes: Vec<_> = requests
            .iter()
            .filter(|request| request.method == "GET")
            .map(|request| request.target.as_str())
            .collect();
        assert_eq!(
            probes,
            [
                "/mcp",
                "/resource",
                "/.well-known/oauth-authorization-server/tenant",
                "/.well-known/openid-configuration/tenant",
                "/tenant/.well-known/openid-configuration",
                "/tenant/.well-known/oauth-authorization-server",
            ]
        );
        let token_resources: Vec<_> = requests
            .iter()
            .filter(|request| request.target == "/token")
            .map(|request| request.form().get("resource").cloned())
            .collect();
        assert_eq!(
            token_resources,
            [Some(advertised.clone()), Some(advertised)],
            "the code exchange and the refresh"
        );
    }

    #[test]
    fn discovery_adopts_the_origin_issuer_only_when_no_server_was_advertised() {
        let fixture = OAuthFixture::serve(&["none"], |origin, _, request| {
            let json =
                |body: Value| http_response("200 OK", "", "application/json", &body.to_string());
            let challenge = |metadata: &str| {
                http_response(
                    "401 Unauthorized",
                    &format!(
                        "WWW-Authenticate: Bearer resource_metadata=\"{origin}{metadata}\"\r\n"
                    ),
                    "application/json",
                    "{}",
                )
            };
            let document = |issuer: String| {
                json(json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{origin}/v1/authorize"),
                    "token_endpoint": "https://cf.mcp.example/v1/token",
                    "code_challenge_methods_supported": ["S256"],
                }))
            };
            match request.target.as_str() {
                // Atlassian: no resource metadata, and the origin's own
                // document names an issuer on another host.
                "/v1/mcp" => http_response(
                    "401 Unauthorized",
                    "WWW-Authenticate: Bearer realm=\"mcp\"\r\n",
                    "application/json",
                    "{}",
                ),
                "/.well-known/oauth-authorization-server" => {
                    document("https://cf.mcp.example".to_string())
                }
                // An advertised issuer whose every location serves the root document.
                "/b/mcp" => challenge("/prm-b"),
                "/prm-b" => json(json!({
                    "resource": format!("{origin}/b/mcp"),
                    "authorization_servers": [format!("{origin}/tenant")],
                })),
                "/.well-known/oauth-authorization-server/tenant"
                | "/.well-known/openid-configuration/tenant"
                | "/tenant/.well-known/openid-configuration"
                | "/tenant/.well-known/oauth-authorization-server" => {
                    document(format!("{origin}/"))
                }
                // Resource metadata for a sibling resource on the same origin.
                "/a/mcp" => challenge("/prm-a"),
                "/prm-a" => json(json!({
                    "resource": format!("{origin}/other"),
                    "authorization_servers": [format!("{origin}/")],
                })),
                _ => http_response("404 Not Found", "", "application/json", "{}"),
            }
        });
        let atlassian = discovered(&fixture, "/v1/mcp").expect("origin fallback discovery");
        assert_eq!(atlassian.issuer, "https://cf.mcp.example/");
        assert_eq!(atlassian.token_endpoint, "https://cf.mcp.example/v1/token");
        assert_eq!(atlassian.resource, None);
        for (path, message) in [
            ("/b/mcp", "does not match its advertised identity"),
            ("/a/mcp", "does not match the configured MCP endpoint"),
        ] {
            let refused = discovered(&fixture, path).err().map(|err| err.to_string());
            assert_eq!(
                refused.as_ref().map(|text| text.contains(message)),
                Some(true),
                "{path}: {refused:?}"
            );
        }
        assert_eq!(
            targets(&fixture),
            [
                "/v1/mcp",
                "/.well-known/oauth-protected-resource/v1/mcp",
                "/.well-known/oauth-protected-resource",
                "/.well-known/oauth-authorization-server",
                "/b/mcp",
                "/prm-b",
                "/.well-known/oauth-authorization-server/tenant",
                "/.well-known/openid-configuration/tenant",
                "/tenant/.well-known/openid-configuration",
                "/tenant/.well-known/oauth-authorization-server",
                "/a/mcp",
                "/prm-a",
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials() -> Credentials {
        Credentials {
            issuer: "https://issuer.example/".into(),
            token_endpoint: "https://issuer.example/token".into(),
            client_id: "native-client".into(),
            client_secret: None,
            auth_method: "none".into(),
            scope: None,
            access_token: "old-access".into(),
            refresh_token: Some("old-refresh".into()),
            expires_at_ms: Some(i64::MAX),
            resource: None,
        }
    }

    fn record(binding: &AuthBinding) -> Record {
        Record {
            version: 1,
            identity: binding.identity.clone(),
            resource: binding.resource.clone(),
            epoch: "login-one".into(),
            revision: "revision-one".into(),
            revoked: false,
            credentials: Some(credentials()),
            static_fingerprint: binding.static_fingerprint.clone(),
        }
    }

    #[test]
    fn missing_anonymous_store_does_not_create_a_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = temp.path().join("not-created");
        let binding = AuthBinding::new(&global, "server", "http://remote.example/mcp").unwrap();
        assert!(binding.read_sync().unwrap().is_none());
        assert!(
            !global.exists(),
            "anonymous HTTP must not require writable auth storage"
        );
    }

    #[test]
    fn managed_credentials_take_over_only_the_explicitly_selected_authored_header() {
        let temp = tempfile::tempdir().expect("credential directory");
        let identity = "header-free-definition";
        let resource = "http://127.0.0.1:9/mcp";
        let ordinary = AuthBinding::new(temp.path(), identity, resource).expect("ordinary binding");
        let first = record(&ordinary);
        ordinary
            .write_sync(None, first.clone(), None)
            .expect("existing managed login");
        let authored = AuthBinding::new(temp.path(), identity, resource)
            .expect("authored binding")
            .for_static_authorization("authored-first".to_string())
            .with_static_authorization(Some("Bearer configured-first".to_string()));
        assert!(
            !authored
                .has_managed_record()
                .expect("unrelated managed login")
        );
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            assert_eq!(
                authored
                    .authorization_header(false)
                    .await
                    .expect("configured header")
                    .as_deref(),
                Some("Bearer configured-first")
            );
        });
        let takeover = Record {
            epoch: "explicit-takeover".to_string(),
            revision: "explicit-takeover-revision".to_string(),
            static_fingerprint: Some("authored-first".to_string()),
            ..first.clone()
        };
        ordinary
            .write_sync(Some((first.epoch, first.revision)), takeover, None)
            .expect("explicit takeover");
        runtime.block_on(async {
            assert!(
                authored
                    .authorization_header(false)
                    .await
                    .expect_err("retire prior session")
                    .to_string()
                    .contains("MCP_AUTH_CHANGED")
            );
            let fresh = AuthBinding::new(temp.path(), identity, resource)
                .expect("fresh binding")
                .for_static_authorization("authored-first".to_string());
            assert!(fresh.has_managed_record().expect("matching takeover"));
            assert_eq!(
                fresh
                    .authorization_header(false)
                    .await
                    .expect("managed header")
                    .as_deref(),
                Some("Bearer old-access")
            );
            let edited = AuthBinding::new(temp.path(), identity, resource)
                .expect("edited binding")
                .for_static_authorization("authored-second".to_string())
                .with_static_authorization(Some("Bearer configured-second".to_string()));
            assert!(
                !edited
                    .has_managed_record()
                    .expect("different authored credentials")
            );
            assert_eq!(
                edited
                    .authorization_header(false)
                    .await
                    .expect("new authored header")
                    .as_deref(),
                Some("Bearer configured-second")
            );
        });
    }

    #[test]
    fn logout_after_source_repair_retains_the_marker_that_suppresses_the_old_header() {
        let temp = tempfile::tempdir().expect("credential directory");
        let binding = AuthBinding::new(
            temp.path(),
            "header-free-definition",
            "http://127.0.0.1:9/mcp",
        )
        .expect("repaired binding");
        let mut login = record(&binding);
        login.static_fingerprint = Some("original-authored-header".to_string());
        binding
            .write_sync(None, login, None)
            .expect("takeover login");
        let admit: Admission = Arc::new(|| Ok(()));
        binding
            .forget_sync(&admit)
            .expect("logout from repaired configuration");
        let tombstone = binding
            .read_sync()
            .expect("stored logout")
            .expect("tombstone");
        assert!(tombstone.revoked);
        assert_eq!(
            tombstone.static_fingerprint.as_deref(),
            Some("original-authored-header")
        );
        let old_definition = AuthBinding::new(
            temp.path(),
            "header-free-definition",
            "http://127.0.0.1:9/mcp",
        )
        .expect("old definition")
        .for_static_authorization("original-authored-header".to_string())
        .with_static_authorization(Some("Bearer stale".to_string()));
        assert!(
            old_definition
                .has_managed_record()
                .expect("logout owns the old header")
        );
        let runtime = asupersync::runtime::RuntimeBuilder::current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            assert!(
                old_definition
                    .authorization_header(false)
                    .await
                    .expect_err("no static fallback after logout")
                    .to_string()
                    .contains("MCP_AUTH_REQUIRED")
            );
        });
    }

    #[test]
    fn transport_pins_login_epoch_but_accepts_rotated_revision() {
        let temp = tempfile::tempdir().unwrap();
        let binding =
            AuthBinding::new(temp.path(), "server", "https://resource.example/mcp").unwrap();
        let first = record(&binding);
        binding.observe(Some(&first)).unwrap();
        let mut refreshed = first.clone();
        refreshed.revision = "new-revision".into();
        binding.observe(Some(&refreshed)).unwrap();
        refreshed.epoch = "different-account".into();
        assert!(binding.observe(Some(&refreshed)).is_err());
        assert!(binding.observe(None).is_err());
        let anonymous =
            AuthBinding::new(temp.path(), "server", "https://resource.example/mcp").unwrap();
        anonymous.observe(None).unwrap();
        assert!(
            anonymous.observe(Some(&first)).is_err(),
            "old anonymous cleanup must not borrow a new login"
        );
    }

    #[test]
    fn durable_revision_cas_prevents_late_refresh_resurrecting_logout() {
        let temp = tempfile::tempdir().unwrap();
        let binding =
            AuthBinding::new(temp.path(), "server", "https://resource.example/mcp").unwrap();
        let first = record(&binding);
        binding.write_sync(None, first.clone(), None).unwrap();
        let version = Some((first.epoch.clone(), first.revision.clone()));
        let tombstone = Record {
            epoch: "logout".into(),
            revision: "logout-revision".into(),
            revoked: true,
            credentials: None,
            ..first.clone()
        };
        binding
            .write_sync(version.clone(), tombstone, None)
            .unwrap();
        let late_refresh = Record {
            revision: "late-refresh".into(),
            ..first
        };
        assert!(binding.write_sync(version, late_refresh, None).is_err());
        let persisted = binding.read_sync().unwrap().unwrap();
        assert!(persisted.revoked);
        assert!(persisted.credentials.is_none());
        assert!(header_for(&persisted).is_err());
    }

    #[test]
    fn logout_rechecks_withdrawal_at_commit_admission() {
        let temp = tempfile::tempdir().unwrap();
        let binding =
            AuthBinding::new(temp.path(), "server", "https://resource.example/mcp").unwrap();
        let original = record(&binding);
        binding.write_sync(None, original.clone(), None).unwrap();

        // Withdraw the attempt after its first check, as happens when the
        // outer future is dropped while the blocking worker waits for a lock.
        let active = Arc::new(AtomicBool::new(true));
        let attempt = Arc::new(Mutex::new(Some(Attempt(Arc::clone(&active)))));
        let check: Admission = Arc::new(move || {
            if !active.load(Ordering::Acquire) {
                return Err(error("CANCELLED", "MCP logout was cancelled"));
            }
            drop(attempt.lock().unwrap().take());
            Ok(())
        });
        assert!(binding.forget_sync(&check).is_err());
        let persisted = binding.read_sync().unwrap().unwrap();
        assert_eq!(persisted.epoch, original.epoch);
        assert!(!persisted.revoked);
        assert_eq!(persisted.credentials.unwrap().access_token, "old-access");
    }

    #[test]
    fn browser_login_accepts_token_rotation_but_rejects_a_new_login_or_logout() {
        let temp = tempfile::tempdir().unwrap();
        let binding =
            AuthBinding::new(temp.path(), "server", "https://resource.example/mcp").unwrap();
        let first = record(&binding);
        binding.write_sync(None, first.clone(), None).unwrap();
        let expected_epoch = Some(first.epoch.clone());
        let rotated = Record {
            revision: "rotated".into(),
            ..first.clone()
        };
        binding
            .write_sync(
                Some((first.epoch.clone(), first.revision.clone())),
                rotated,
                None,
            )
            .unwrap();
        let login = Record {
            epoch: "new-login".into(),
            revision: "new-login-revision".into(),
            ..first.clone()
        };
        binding
            .write_with_expectation(
                ExpectedWrite::Epoch(expected_epoch.clone()),
                login.clone(),
                None,
            )
            .unwrap();
        assert_eq!(binding.read_sync().unwrap().unwrap().epoch, "new-login");
        assert!(
            binding
                .write_with_expectation(ExpectedWrite::Epoch(expected_epoch), first.clone(), None)
                .is_err()
        );

        let tombstone = Record {
            epoch: "logout".into(),
            revision: "logout-revision".into(),
            revoked: true,
            credentials: None,
            ..login.clone()
        };
        binding
            .write_sync(
                Some((login.epoch.clone(), login.revision.clone())),
                tombstone,
                None,
            )
            .unwrap();
        assert!(
            binding
                .write_with_expectation(ExpectedWrite::Epoch(Some(login.epoch)), first, None)
                .is_err()
        );
        assert!(binding.read_sync().unwrap().unwrap().revoked);
    }

    #[test]
    fn credential_identity_includes_server_definition_and_resource() {
        let temp = tempfile::tempdir().unwrap();
        let a = AuthBinding::new(temp.path(), "config-a", "https://resource.example/mcp").unwrap();
        let b = AuthBinding::new(temp.path(), "config-b", "https://resource.example/mcp").unwrap();
        let c =
            AuthBinding::new(temp.path(), "config-a", "https://resource.example/other").unwrap();
        assert_ne!(a.path, b.path);
        assert_ne!(a.path, c.path);
        a.write_sync(None, record(&a), None).unwrap();
        let mut wrong = record(&a);
        wrong.identity = "config-b".into();
        let mut storage = AuthStorage::empty_at(a.path.clone());
        storage.set(
            STORE_KEY,
            AuthCredential::Unknown(serde_json::to_value(wrong).unwrap()),
        );
        storage.save().unwrap();
        assert!(a.read_sync().is_err());
    }

    #[test]
    fn token_response_requires_bearer_and_preserves_optional_refresh_token() {
        assert!(parse_tokens(&json!({"token_type":"Bearer"}), credentials()).is_err());
        assert!(
            parse_tokens(
                &json!({"access_token":"", "token_type":"Bearer"}),
                credentials()
            )
            .is_err()
        );
        assert!(
            parse_tokens(
                &json!({"access_token":"good", "token_type":"mac"}),
                credentials()
            )
            .is_err()
        );
        assert!(
            parse_tokens(
                &json!({"access_token":"x\r\ny", "token_type":"Bearer"}),
                credentials()
            )
            .is_err()
        );
        assert!(
            parse_tokens(
                &json!({"access_token":"good", "token_type":"Bearer", "expires_in":0}),
                credentials()
            )
            .is_err()
        );
        let rotated = parse_tokens(
            &json!({
                "access_token":"new-access", "token_type":"Bearer", "expires_in":3600,
                "refresh_token":"rotated-refresh",
            }),
            credentials(),
        )
        .unwrap();
        assert_eq!(rotated.refresh_token.as_deref(), Some("rotated-refresh"));
        let unchanged = parse_tokens(
            &json!({"access_token":"new-access", "token_type":"bearer"}),
            credentials(),
        )
        .unwrap();
        assert_eq!(unchanged.refresh_token.as_deref(), Some("old-refresh"));
    }

    #[test]
    fn token_lifetime_accepts_a_decimal_string_and_defaults_only_when_refreshable() {
        let lifetime = |response: Value, credentials: Credentials| {
            let before = now_ms();
            parse_tokens(&response, credentials)
                .map(|parsed| parsed.expires_at_ms.map(|at| (at - before) / 1000))
                .map_err(|err| err.to_string())
        };
        let token = |expires_in: Value| json!({"access_token":"new-access", "token_type":"Bearer", "expires_in": expires_in});
        let mut public = credentials();
        public.refresh_token = None;
        assert_eq!(lifetime(token(json!("120")), credentials()), Ok(Some(120)));
        assert_eq!(lifetime(token(Value::Null), credentials()), Ok(Some(3600)));
        assert_eq!(
            lifetime(
                json!({"access_token":"new-access", "token_type":"Bearer"}),
                credentials()
            ),
            Ok(Some(3600)),
            "a refresh response that states no lifetime"
        );
        assert_eq!(lifetime(token(Value::Null), public), Ok(None));
        assert_eq!(
            lifetime(token(json!("soon")), credentials())
                .err()
                .map(|err| err.contains("positive number of seconds")),
            Some(true)
        );
    }

    #[test]
    fn callback_requires_exact_path_state_host_and_issuer() {
        let redirect = "http://127.0.0.1:43210/oauth/callback";
        let request =
            |target: &str| format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:43210\r\n\r\n");
        let good = request(
            "/oauth/callback?code=approved&state=random&iss=https%3A%2F%2Fissuer.example%2F",
        );
        assert!(
            matches!(parse_callback(good.as_bytes(), redirect, "random", "https://issuer.example/", true), Callback::Code(code) if code == "approved")
        );
        for target in [
            "/favicon.ico?code=approved&state=random",
            "/oauth/callback?code=approved&state=wrong",
            "/oauth/callback?code=approved&state=random&state=random",
            "/oauth/callback?code=approved&state=random&iss=https%3A%2F%2Fevil.example%2F",
            "/oauth/callback?code=approved&state=random",
            "/oauth/callback?code=approved&error=denied&state=random",
        ] {
            assert!(matches!(
                parse_callback(
                    request(target).as_bytes(),
                    redirect,
                    "random",
                    "https://issuer.example/",
                    true
                ),
                Callback::Ignore
            ));
        }
        let wrong_host = good.replace("Host: 127.0.0.1:43210", "Host: attacker.example");
        assert!(matches!(
            parse_callback(
                wrong_host.as_bytes(),
                redirect,
                "random",
                "https://issuer.example/",
                true
            ),
            Callback::Ignore
        ));
    }

    #[test]
    fn discovery_rejects_insecure_remote_endpoints_and_preserves_quoted_commas() {
        assert!(checked_url("http://remote.example/token").is_err());
        assert!(checked_url("https://user:secret@issuer.example/token").is_err());
        assert!(checked_url("https://issuer.example/token#fragment").is_err());
        assert!(checked_url("http://127.0.0.1:43210/token").is_ok());
        assert!(checked_url("http://[::1]:43210/token").is_ok());
        let params = bearer_parameters(
            "Bearer resource_metadata=\"https://resource.example/a,b\", scope=\"read write\"",
        )
        .unwrap();
        assert_eq!(params["resource_metadata"], "https://resource.example/a,b");
        assert_eq!(params["scope"], "read write");
        assert!(bearer_parameters("Bearer scope=\"read\", scope=\"write\"").is_err());
    }
}
