//! Subscription providers use Rig's OAuth clients and Mokuzu-owned credential files.
//! Only explicit CLI or TUI sign-in may start a device flow; background requests fail promptly.
//! xAI, for Grok models and Grok Voice, has no Rig client, so its device flow and refresh live here.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderMap, HeaderValue};
use rig_core::ProviderError;
use rig_core::completion::{CompletionRequest, CompletionResponse};
use rig_core::providers::auth::{AuthContext, AuthError, DeviceCodeHandler, FileTokenStore};
use rig_core::providers::openai::wire::CallerIdentity;
use rig_core::providers::openai::{OpenAIConfig, Route};
use rig_core::providers::{chatgpt, copilot, xai};
use rig_reqwest::ReqwestClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Api, Config, Provider};

#[derive(Clone)]
enum Client {
    Copilot(copilot::auth::Authenticator),
    Chatgpt(chatgpt::auth::Authenticator),
}

impl Client {
    /// The current credential, renewed when it ran out; signs in first if that is allowed.
    async fn credential(&self, http: &ReqwestClient) -> Result<AuthContext, AuthError> {
        match self {
            Self::Copilot(auth) => auth.auth_context(http).await,
            Self::Chatgpt(auth) => auth.auth_context(http).await,
        }
    }
}

// Clones share Rig's authentication mutex. Reviewers, conversation titles, and swarm
// workers must not each refresh the same rotating ChatGPT token independently.
struct CachedClient {
    client: Client,
    // Rig serializes refreshes within a client, but not between processes. Keep one
    // process per credential directory without serializing inference requests.
    _lease: fs::File,
}

type Clients = BTreeMap<(PathBuf, Provider), CachedClient>;
static CLIENTS: OnceLock<Mutex<Clients>> = OnceLock::new();

/// Whose sign-in a request is sent with.
enum Account {
    Subscription {
        client: Client,
        api: Api,
    },
    /// Grok over xAI's Responses API.
    Xai(Arc<Xai>),
}

/// A subscription's model; each request is sent with the sign-in's current token.
pub(crate) struct Model {
    account: Account,
    http: ReqwestClient,
    name: String,
    /// Names the conversation; ChatGPT routes its prompt cache by it.
    session: String,
}

impl Model {
    /// `session` names the conversation, for providers that route by it to keep their cache.
    pub fn new(config: &Config, session: &str) -> Result<Self> {
        let mut headers = HeaderMap::new();
        if config.provider == Provider::Xai {
            // Routes a conversation to the server holding its prompt cache.
            headers.insert(
                "x-grok-conv-id",
                HeaderValue::from_str(session).context("invalid session id")?,
            );
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("mokuzu/", env!("CARGO_PKG_VERSION")))
            .timeout(crate::agent::MODEL_TIMEOUT)
            .default_headers(headers)
            .build()
            .context("failed to build HTTP client")?;
        let account = if config.provider == Provider::Xai {
            Account::Xai(Xai::shared(&config.path)?)
        } else {
            Account::Subscription {
                client: Self::shared_client(config)?,
                api: config.api,
            }
        };
        Ok(Self {
            account,
            http: http.into(),
            name: config.model.clone(),
            session: session.to_owned(),
        })
    }

    /// The process's one client for `config`'s sign-in.
    fn shared_client(config: &Config) -> Result<Client> {
        let dir = credentials_dir(&config.path, config.provider)?;
        let mut clients = CLIENTS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| anyhow::anyhow!("OAuth client cache is unavailable"))?;
        let cached = match clients.entry((dir.clone(), config.provider)) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(CachedClient {
                _lease: lease(&dir)?,
                client: client(config.provider, &dir, false)?,
            }),
        };
        Ok(cached.client.clone())
    }

    pub async fn complete(
        &self,
        mut request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let config = match &self.account {
            Account::Subscription { client, api } => {
                let credential = client
                    .credential(&self.http)
                    .await
                    .map_err(|err| match err {
                        // A dropped connection or a 503 while renewing is worth a resend.
                        AuthError::Http(err) | AuthError::Reply { source: err, .. } => err.into(),
                        err => ProviderError::request(err),
                    })?;
                match client {
                    Client::Copilot(_) => copilot_config(credential, *api),
                    Client::Chatgpt(_) => {
                        request.options.cache_key = Some(self.session.clone());
                        chatgpt_config(credential)
                    }
                }
            }
            Account::Xai(xai) => {
                let token = xai.token().await.map_err(ProviderError::request)?;
                OpenAIConfig::with_key(&xai::DIALECT, token)
            }
        };
        config
            .connect(self.http.clone())
            .completion(&self.name)
            .call(request)
            .await
    }
}

fn copilot_config(credential: AuthContext, api: Api) -> OpenAIConfig {
    // Rig picks the route from its own model list; `model.api` decides here.
    let route = match api {
        Api::Responses => Route::Responses,
        _ => Route::Chat,
    };
    let config = OpenAIConfig::with_key(&copilot::DIALECT, credential.api_key).with_route(route);
    match credential.api_base {
        Some(base) => config.with_base_url(base),
        None => config,
    }
}

fn chatgpt_config(credential: AuthContext) -> OpenAIConfig {
    let mut config = OpenAIConfig::with_key(&chatgpt::DIALECT, credential.api_key);
    config.account_id = credential.account_id;
    config.instructions = None;
    config.identity = Some(CallerIdentity {
        originator: "mokuzu".to_owned(),
        user_agent: concat!("mokuzu/", env!("CARGO_PKG_VERSION")).to_owned(),
    });
    match credential.api_base {
        Some(base) => config.with_base_url(base),
        None => config,
    }
}

fn lease(dir: &Path) -> Result<fs::File> {
    let path = dir.join(".lock");
    if let Ok(metadata) = fs::symlink_metadata(&path)
        && (!metadata.is_file() || metadata.file_type().is_symlink())
    {
        bail!("OAuth lock must be a regular file: {}", path.display());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.try_lock().context("OAuth credentials are already in use; stop the running Mokuzu process before logging in or starting another one")?;
    Ok(file)
}

fn client(provider: Provider, dir: &Path, interactive: bool) -> Result<Client> {
    client_with_prompt(provider, dir, interactive, |url, code| {
        eprintln!("Open {url} and enter {code}");
    })
}

fn client_with_prompt(
    provider: Provider,
    dir: &Path,
    interactive: bool,
    on_prompt: impl Fn(String, String) + Send + Sync + 'static,
) -> Result<Client> {
    adopt_old_sign_in(provider, dir).context("failed to carry over the saved sign-in")?;
    // The store reads only regular files and keeps them 0600.
    let store = FileTokenStore::new(dir);
    let prompt =
        DeviceCodeHandler::new(move |prompt| on_prompt(prompt.verification_uri, prompt.user_code));
    Ok(match provider {
        Provider::GithubCopilot => Client::Copilot(copilot::auth::Authenticator::new(
            copilot::auth::AuthSource::OAuth,
            store,
            prompt,
            interactive,
        )),
        Provider::Chatgpt => Client::Chatgpt(chatgpt::auth::Authenticator::new(
            chatgpt::auth::AuthSource::OAuth,
            store,
            prompt,
            interactive,
        )),
        _ => bail!("{} does not use OAuth", provider.section()),
    })
}

/// Moves a sign-in saved by mokuzu 0.6.41 or older to the file rig keeps it in now. Call it with
/// the lease held, so a running older process doesn't lose its files.
fn adopt_old_sign_in(provider: Provider, dir: &Path) -> Result<()> {
    match provider {
        Provider::Chatgpt => {
            let (old, new) = (dir.join("auth.json"), dir.join("chatgpt.json"));
            if old.exists() && !new.exists() {
                fs::rename(old, new)?;
            }
        }
        Provider::GithubCopilot => {
            let (old, new) = (dir.join("access-token"), dir.join("copilot.json"));
            if old.exists() && !new.exists() {
                let token = fs::read_to_string(&old)?;
                if !token.trim().is_empty() {
                    // Rig trades the GitHub token for a fresh Copilot key on the next request.
                    let record = serde_json::json!({"github_token": token.trim()});
                    save_private(&new, &serde_json::to_vec(&record)?)?;
                }
            }
            for name in ["access-token", "api-key.json"] {
                match fs::remove_file(dir.join(name)) {
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        return Err(err.into());
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Writes `path` whole and owner-only, so a crash mid-write never loses a credential.
fn save_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    Ok(())
}

/// Keep credentials beside the chosen config, never in Rig's shared default cache.
fn credentials_dir(config: &Path, provider: Provider) -> Result<PathBuf> {
    if !provider.uses_oauth() {
        bail!("{} does not use OAuth", provider.section());
    }
    Ok(fs::canonicalize(private_dir(config, provider.section())?)?)
}

/// `oauth/<section>` beside the config, created owner-only.
fn private_dir(config: &Path, section: &str) -> Result<PathBuf> {
    let parent = config
        .parent()
        .context("config path has no parent directory")?;
    let root = parent.join("oauth");
    let dir = root.join(section);
    for path in [&root, &dir] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            bail!(
                "OAuth credential directory must be a real directory: {}",
                path.display()
            );
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

// xAI's shared CLI OAuth client, the one Grok's own tools sign in with; its consent screen may
// say Grok Build. The scopes let a SuperGrok or X Premium sign-in call api.x.ai.
const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";
const XAI_DISCOVERY: &str = "https://auth.x.ai/.well-known/openid-configuration";
const XAI_DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// Renew this long before the access token runs out, so a call never starts on a dying one.
const XAI_RENEW_EARLY_SECS: i64 = 300;

/// What `auth.json` holds for xAI.
#[derive(Serialize, Deserialize)]
struct XaiTokens {
    access_token: String,
    /// xAI rotates it on every renewal, so the new one must be saved before the old is lost.
    refresh_token: String,
    /// Unix seconds.
    expires_at: i64,
    token_endpoint: String,
}

impl XaiTokens {
    /// From a token endpoint answer; a renewal may leave out the refresh token to keep `refresh`.
    fn from_answer(body: &Value, refresh: Option<&str>, token_endpoint: &str) -> Result<Self> {
        Ok(Self {
            access_token: body["access_token"]
                .as_str()
                .context("xAI sign-in returned no access token")?
                .to_owned(),
            refresh_token: body["refresh_token"]
                .as_str()
                .or(refresh)
                .context("xAI sign-in returned no refresh token")?
                .to_owned(),
            expires_at: chrono::Utc::now().timestamp()
                + body["expires_in"]
                    .as_i64()
                    .context("xAI sign-in returned no token lifetime")?,
            token_endpoint: token_endpoint.to_owned(),
        })
    }

    /// Replaces `path` whole, so a crash mid-write never loses the rotated refresh token.
    fn save(&self, path: &Path) -> Result<()> {
        save_private(path, &serde_json::to_vec(self)?)
    }
}

/// The xAI sign-in `mokuzu login xai` saved, renewed in place; one process holds it at a time.
pub struct Xai {
    path: PathBuf,
    web: reqwest::Client,
    tokens: tokio::sync::Mutex<XaiTokens>,
    _lease: fs::File,
}

impl std::fmt::Debug for Xai {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Xai(<redacted>)")
    }
}

static XAI: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Xai>>>> = OnceLock::new();

impl Xai {
    /// The sign-in beside `config`, opened once per process and shared by the model and voice,
    /// since only one holder may renew its rotating refresh token.
    pub fn shared(config: &Path) -> Result<Arc<Self>> {
        let mut open = XAI
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| anyhow::anyhow!("xAI sign-in cache is unavailable"))?;
        if let Some(xai) = open.get(config) {
            return Ok(Arc::clone(xai));
        }
        let xai = Arc::new(Self::open(config)?);
        open.insert(config.to_owned(), Arc::clone(&xai));
        Ok(xai)
    }

    /// Loads the sign-in saved beside `config`.
    fn open(config: &Path) -> Result<Self> {
        let dir = private_dir(config, "xai")?;
        let lease = lease(&dir)?;
        let path = dir.join("auth.json");
        let tokens = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .context("xAI needs a sign-in: run `mokuzu login xai`")?;
        Ok(Self {
            path,
            web: xai_web()?,
            tokens: tokio::sync::Mutex::new(tokens),
            _lease: lease,
        })
    }

    /// A current access token, renewed first when it is about to run out.
    pub async fn token(&self) -> Result<String> {
        let mut tokens = self.tokens.lock().await;
        if tokens.expires_at - XAI_RENEW_EARLY_SECS > chrono::Utc::now().timestamp() {
            return Ok(tokens.access_token.clone());
        }
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", XAI_CLIENT_ID),
            ("refresh_token", tokens.refresh_token.as_str()),
        ];
        let (ok, body) = xai_post(&self.web, &tokens.token_endpoint, &form).await?;
        if !ok {
            bail!(
                "xAI sign-in could not be renewed ({}); run `mokuzu login xai`",
                xai_error(&body)
            );
        }
        let fresh =
            XaiTokens::from_answer(&body, Some(&tokens.refresh_token), &tokens.token_endpoint)?;
        fresh.save(&self.path)?;
        *tokens = fresh;
        Ok(tokens.access_token.clone())
    }

    /// Renews hourly even when idle, so the refresh token never sits unused long enough for
    /// xAI to drop it (an 11-day idle one was rejected).
    pub async fn keep_alive(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            if let Err(error) = self.token().await {
                tracing::warn!("xAI sign-in renewal failed: {error:#}");
            }
        }
    }
}

fn xai_web() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("mokuzu/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build the xAI sign-in client")
}

/// Posts `form` to an xAI OAuth endpoint; whether it succeeded, and the JSON answer.
async fn xai_post(
    web: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
) -> Result<(bool, Value)> {
    let response = web
        .post(url)
        .header("Accept", "application/json")
        .form(form)
        .send()
        .await
        .context("xAI sign-in request failed")?;
    let ok = response.status().is_success();
    let body = response
        .json()
        .await
        .context("xAI sign-in answer unreadable")?;
    Ok((ok, body))
}

fn xai_error(body: &Value) -> &str {
    body["error_description"]
        .as_str()
        .or(body["error"].as_str())
        .unwrap_or("unknown error")
}

/// Endpoint `key` from xAI's discovery document, only if it is on x.ai over HTTPS.
fn xai_endpoint(discovery: &Value, key: &str) -> Result<String> {
    let url = discovery[key]
        .as_str()
        .with_context(|| format!("xAI sign-in discovery has no {key}"))?;
    let parsed = reqwest::Url::parse(url)?;
    let host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() != "https" || !(host == "x.ai" || host.ends_with(".x.ai")) {
        bail!("xAI sign-in discovery points {key} outside x.ai: {url}");
    }
    Ok(url.to_owned())
}

/// Signs in to xAI with a device code, saving the tokens beside `config`. `on_prompt` gets the
/// URL to open and the code to enter there.
pub async fn login_xai(
    config: &Path,
    on_prompt: impl Fn(String, String) + Send + Sync + 'static,
) -> Result<()> {
    let dir = private_dir(config, "xai")?;
    let _lease = lease(&dir)?;
    let web = xai_web()?;
    let discovery: Value = web
        .get(XAI_DISCOVERY)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("xAI sign-in discovery failed")?
        .json()
        .await
        .context("xAI sign-in discovery unreadable")?;
    let device_endpoint = xai_endpoint(&discovery, "device_authorization_endpoint")?;
    let token_endpoint = xai_endpoint(&discovery, "token_endpoint")?;
    let form = [("client_id", XAI_CLIENT_ID), ("scope", XAI_SCOPE)];
    let (ok, device) = xai_post(&web, &device_endpoint, &form).await?;
    if !ok {
        bail!("xAI refused the sign-in: {}", xai_error(&device));
    }
    let field = |key: &str| {
        device[key]
            .as_str()
            .with_context(|| format!("xAI sign-in returned no {key}"))
    };
    let device_code = field("device_code")?;
    let url = field("verification_uri_complete").or_else(|_| field("verification_uri"))?;
    on_prompt(url.to_owned(), field("user_code")?.to_owned());
    let mut interval = Duration::from_secs(device["interval"].as_u64().unwrap_or(5));
    let deadline =
        Instant::now() + Duration::from_secs(device["expires_in"].as_u64().unwrap_or(1800));
    while Instant::now() < deadline {
        tokio::time::sleep(interval).await;
        let form = [
            ("grant_type", XAI_DEVICE_GRANT),
            ("client_id", XAI_CLIENT_ID),
            ("device_code", device_code),
        ];
        let (ok, body) = xai_post(&web, &token_endpoint, &form).await?;
        if ok {
            return XaiTokens::from_answer(&body, None, &token_endpoint)?
                .save(&dir.join("auth.json"));
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += Duration::from_secs(5),
            _ => bail!("xAI sign-in failed: {}", xai_error(&body)),
        }
    }
    bail!("the xAI sign-in code expired; try again")
}

pub async fn login(config: &Path, provider: Provider) -> Result<()> {
    login_with_prompt(config, provider, |url, code| {
        eprintln!("Open {url} and enter {code}");
    })
    .await?;
    eprintln!(
        "Signed in to {}. Select it with `mokuzu configure`.",
        provider.section()
    );
    Ok(())
}

/// Whether another process, such as a running `mokuzu serve`, holds the sign-in in
/// `oauth/<section>`.
pub fn in_use(config: &Path, section: &str) -> Result<bool> {
    match lease(&private_dir(config, section)?) {
        Ok(_) => Ok(false),
        Err(err)
            if err
                .downcast_ref::<fs::TryLockError>()
                .is_some_and(|err| matches!(err, fs::TryLockError::WouldBlock)) =>
        {
            Ok(true)
        }
        Err(err) => Err(err),
    }
}

/// Forgets the sign-in in `oauth/<section>`, so the next sign-in may pick another account.
pub fn sign_out(config: &Path, section: &str) -> Result<()> {
    let dir = private_dir(config, section)?;
    let _lease = lease(&dir)?;
    // Every provider's token files; each directory holds only its own.
    for name in [
        "chatgpt.json",
        "copilot.json",
        "auth.json",
        // Copilot's before 0.6.42.
        "access-token",
        "api-key.json",
    ] {
        match fs::remove_file(dir.join(name)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
    }
    Ok(())
}

pub async fn login_with_prompt(
    config: &Path,
    provider: Provider,
    on_prompt: impl Fn(String, String) + Send + Sync + 'static,
) -> Result<()> {
    if provider == Provider::Xai {
        return login_xai(config, on_prompt).await;
    }
    let dir = credentials_dir(config, provider)?;
    let _lease = lease(&dir)?;
    let client = client_with_prompt(provider, &dir, true, on_prompt)?;
    let http = ReqwestClient::from(reqwest::Client::new());
    client.credential(&http).await.context(match client {
        Client::Copilot(_) => "GitHub Copilot login failed",
        Client::Chatgpt(_) => {
            "ChatGPT login failed; enable device code authorization in ChatGPT settings if needed"
        }
    })?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rig_core::message::{AssistantContent, AssistantMessage, Message, Origin};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config_path() -> PathBuf {
        // Parallel tests can read the same clock tick, so a counter keeps their folders apart.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        std::env::temp_dir()
            .join(format!(
                "mokuzu-oauth-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ))
            .join("config.toml")
    }

    #[test]
    fn sign_out_waits_for_the_holder_then_forgets_the_tokens() {
        let config = config_path();
        let dir = credentials_dir(&config, Provider::Chatgpt).unwrap();
        fs::write(dir.join("chatgpt.json"), b"{\"tokens\":1}").unwrap();
        let holder = lease(&dir).unwrap();
        assert!(in_use(&config, "chatgpt").unwrap());
        assert!(sign_out(&config, "chatgpt").is_err());
        assert!(
            dir.join("chatgpt.json").exists(),
            "a held sign-in must survive"
        );
        drop(holder);
        assert!(!in_use(&config, "chatgpt").unwrap());
        sign_out(&config, "chatgpt").unwrap();
        assert!(!dir.join("chatgpt.json").exists());
        sign_out(&config, "chatgpt").unwrap();
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    /// Sign-ins saved through rig 0.42 keep working without a new login.
    #[tokio::test]
    async fn sign_ins_saved_by_older_versions_are_carried_over() {
        crate::install_tls_provider();
        let http = ReqwestClient::from(reqwest::Client::new());
        let config = config_path();
        let chatgpt = credentials_dir(&config, Provider::Chatgpt).unwrap();
        let saved = json!({"access_token": "saved-access", "refresh_token": "r", "id_token": null,
            "expires_at": chrono::Utc::now().timestamp() + 3600, "account_id": "acct"});
        fs::write(chatgpt.join("auth.json"), saved.to_string()).unwrap();
        for _ in 0..2 {
            let credential = client(Provider::Chatgpt, &chatgpt, false)
                .unwrap()
                .credential(&http)
                .await
                .unwrap();
            assert_eq!(credential.api_key.expose(), "saved-access");
            assert_eq!(credential.account_id.as_deref(), Some("acct"));
        }

        let copilot = credentials_dir(&config, Provider::GithubCopilot).unwrap();
        fs::write(copilot.join("access-token"), "gho_saved\n").unwrap();
        fs::write(copilot.join("api-key.json"), "{}").unwrap();
        for _ in 0..2 {
            client(Provider::GithubCopilot, &copilot, false).unwrap();
        }
        let path = copilot.join("copilot.json");
        let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record["github_token"], "gho_saved");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!copilot.join("access-token").exists());
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn credential_directories_are_private_and_isolated() {
        let config = config_path();
        let copilot = credentials_dir(&config, Provider::GithubCopilot).unwrap();
        let chatgpt = credentials_dir(&config, Provider::Chatgpt).unwrap();
        assert_ne!(copilot, chatgpt);
        assert_eq!(
            fs::metadata(&copilot).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_credential_directory_cannot_have_two_refresh_owners() {
        let config = config_path();
        let dir = credentials_dir(&config, Provider::Chatgpt).unwrap();
        let guard = lease(&dir).unwrap();
        assert!(lease(&dir).is_err());
        drop(guard);
        assert!(lease(&dir).is_ok());
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn xai_renews_a_dying_token_and_keeps_the_rotated_refresh_token() {
        let config = config_path();
        let missing = Xai::open(&config).unwrap_err();
        assert!(format!("{missing:#}").contains("mokuzu login xai"));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !String::from_utf8_lossy(&request).contains("refresh_token=old-refresh") {
                let mut chunk = [0; 4096];
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0, "renewal must send the saved refresh token");
                request.extend_from_slice(&chunk[..read]);
            }
            let body = json!({"access_token": "new-access", "refresh_token": "new-refresh",
                "expires_in": 21600})
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let path = private_dir(&config, "xai").unwrap().join("auth.json");
        XaiTokens {
            access_token: "old-access".to_owned(),
            refresh_token: "old-refresh".to_owned(),
            expires_at: chrono::Utc::now().timestamp() + 60,
            token_endpoint: endpoint,
        }
        .save(&path)
        .unwrap();
        let xai = Xai::open(&config).unwrap();
        assert!(Xai::open(&config).is_err(), "one process renews at a time");
        assert_eq!(xai.token().await.unwrap(), "new-access");
        server.await.unwrap();
        assert_eq!(
            xai.token().await.unwrap(),
            "new-access",
            "fresh tokens are reused"
        );
        let saved: XaiTokens = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.refresh_token, "new-refresh");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn background_clients_fail_without_starting_a_device_flow() {
        crate::install_tls_provider();
        for provider in [Provider::GithubCopilot, Provider::Chatgpt] {
            let config = config_path();
            let dir = credentials_dir(&config, provider).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                client(provider, &dir, false)
                    .unwrap()
                    .credential(&ReqwestClient::from(reqwest::Client::new()))
                    .await
                    .is_err()
            })
            .await
            .expect("a service must not wait for an interactive login");
            assert!(result);
            fs::remove_dir_all(config.parent().unwrap()).unwrap();
        }
    }

    /// A local HTTP peer exercises Rig's real request conversion and reply parsing.
    pub(crate) async fn reply_server(
        body: String,
        sse: bool,
    ) -> (String, tokio::task::JoinHandle<(String, Value)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (headers, body_start) = loop {
                let mut chunk = [0; 8192];
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0, "HTTP request was cut short");
                bytes.extend_from_slice(&chunk[..read]);
                assert!(bytes.len() < 1_000_000);
                if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                    let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break (headers, end + 4);
                    }
                }
            };
            let request = serde_json::from_slice(&bytes[body_start..]).unwrap();
            let content_type = if sse {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            (headers, request)
        });
        (url, task)
    }

    #[tokio::test]
    async fn both_subscription_transports_return_tool_calls_for_mokuzu_to_approve() {
        crate::install_tls_provider();
        for (chatgpt, responses) in [(false, false), (false, true), (true, true)] {
            let name = if chatgpt {
                "gpt-6.1-sol"
            } else if responses {
                "gpt-6-luna"
            } else {
                "claude-sonnet-5.5"
            };
            let tool = json!({"name": "read_file", "arguments": "{\"path\":\"/tmp/note\"}"});
            let responses_reply = json!({
                "id": "resp_test", "object": "response", "created_at": 1,
                "status": "completed", "model": name,
                "output": [{"type": "function_call", "id": "fc_test", "call_id": "call_test",
                    "name": tool["name"], "arguments": tool["arguments"], "status": "completed"}],
                "tools": [], "usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}
            });
            let response = if chatgpt {
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({
                        "type": "response.completed",
                        "response": responses_reply
                    })
                )
            } else if responses {
                responses_reply.to_string()
            } else {
                json!({"id": "chatcmpl-test", "object": "chat.completion", "created": 1, "model": name,
                    "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                        "role": "assistant", "content": null,
                        "tool_calls": [{"id": "call_test", "type": "function", "function": tool}]
                    }}], "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
                }).to_string()
            };
            let (url, server) = reply_server(response, chatgpt).await;
            let credential = AuthContext {
                api_key: "test-token".into(),
                account_id: chatgpt.then(|| "acct".to_owned()),
                api_base: Some(url),
            };
            let provider = if chatgpt {
                chatgpt_config(credential)
            } else if responses {
                copilot_config(credential, Api::Responses)
            } else {
                copilot_config(credential, Api::Openai)
            };
            let model = provider
                .connect(ReqwestClient::from(reqwest::Client::new()))
                .completion(name);
            let mut config = Config::parse("[opencode-go]\napi_key = \"unused\"\n").unwrap();
            config.effort = crate::config::Effort::Max;
            config.api = if responses {
                Api::Responses
            } else {
                Api::Openai
            };
            let previous = Message::Assistant(
                AssistantMessage::new(vec![
                    AssistantContent::text("Earlier answer")
                        .with_native(json!({"type": "message", "id": "foreign-message-id"})),
                ])
                .with_origin(Origin::new(
                    "anthropic.messages",
                    "anthropic",
                    "claude",
                )),
            );
            let mut request = crate::agent::request(
                &config,
                "Mokuzu owns tools",
                &[previous, Message::user("Read the note")],
                &[],
            );
            let tool_count = request.tools.len();
            if chatgpt {
                request.options.cache_key = Some("conversation".to_owned());
            }
            let response =
                tokio::time::timeout(std::time::Duration::from_secs(5), model.call(request))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                response.provider(),
                if chatgpt { "chatgpt" } else { "copilot" }
            );
            assert!(response.choice.iter().any(|content| matches!(content,
                AssistantContent::ToolCall(call) if call.function.name == "read_file"
                    && call.function.arguments["path"] == "/tmp/note")));
            let (headers, body) = server.await.unwrap();
            assert_eq!(
                body["model"], name,
                "the actual selected model must reach the service"
            );
            assert!(!body.to_string().contains(copilot::GPT_5_3_CODEX));
            assert!(headers.starts_with(if responses {
                "POST /responses "
            } else {
                "POST /chat/completions "
            }));
            assert_eq!(body["tools"].as_array().unwrap().len(), tool_count);
            if responses {
                assert_eq!(body["reasoning"]["effort"], "max", "{body}");
            } else {
                assert_eq!(body["reasoning_effort"], "high", "capped: {body}");
            }
            if chatgpt {
                assert!(headers.contains("session-id: conversation"), "{headers}");
                assert!(headers.contains("originator: mokuzu"), "{headers}");
                assert!(headers.contains("chatgpt-account-id: acct"), "{headers}");
                assert_eq!(body["stream"], true);
                assert_eq!(body["store"], false);
                assert_eq!(body["instructions"], "Mokuzu owns tools");
                assert!(body.get("max_output_tokens").is_none());
                assert!(!body.to_string().contains("foreign-message-id"));
            }
        }
    }
}
