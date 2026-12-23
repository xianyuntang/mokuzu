//! Agent loop over Rig's provider clients, with read-only local tools.

use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderMap, HeaderValue};
use rig_core::completion::{CompletionRequest, CompletionResponse, FinishReason, ToolDefinition};
use rig_core::message::{
    AssistantContent, Image, Message, ToolCall, ToolName, ToolResultContent, UserContent,
};
use rig_core::operation::Completion;
use rig_core::providers::anthropic::{self, AnthropicConfig, ToolInputStreaming};
use rig_core::providers::gemini::GeminiConfig;
use rig_core::providers::openai::{self, OpenAIConfig};
use rig_core::{DynModel, ProviderError};
use rig_reqwest::ReqwestClient;
use serde_json::Value;
use tokio::sync::Notify;

use crate::browser;
use crate::compact;
use crate::config::{Api, Config, Effort, Provider};
use crate::cron;
use crate::db::{self, Db};
use crate::document;
use crate::fetch::{self, Fetcher};
use crate::files;
use crate::manual;
use crate::mcp::Mcp;
use crate::memory;
use crate::oauth;
use crate::review::{self, Guard, Reviewer};
use crate::sandbox;
use crate::search;
use crate::search::WebSearch;
use crate::settings;
use crate::skill;
use crate::swarm;
use crate::todo;
use crate::webhook;

/// Cuts a conversation's running turn short, e.g. on the user's `/stop`.
#[derive(Debug, Default)]
pub struct Stop {
    notify: Notify,
    running: AtomicBool,
}

impl Stop {
    /// Stops the turn in progress; `false` if none is running.
    pub fn stop(&self) -> bool {
        if !self.running.load(Ordering::SeqCst) {
            return false;
        }
        self.notify.notify_waiters();
        true
    }
}

/// The error of a turn cut short by `Stop`.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped by the user")
    }
}

impl std::error::Error for Stopped {}

/// How long a new model gets to answer its test request before a switch is refused.
const PING_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one model request may take, reply included; replies are not streamed.
pub(crate) const MODEL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where the agent talks to the user: a Discord channel.
pub trait Io {
    /// Shows model text to the user.
    async fn say(&mut self, text: &str) -> Result<()>;
    /// Asks the user to approve `action`; anything but an explicit yes is a no.
    async fn confirm(&mut self, action: &str) -> Result<bool>;
    /// Tells the user about something the agent did on its own, like saving a memory.
    async fn note(&mut self, text: &str) -> Result<()> {
        self.say(text).await
    }
    /// Reports how an approved action went.
    async fn ran(&mut self, _output: &str, _ok: bool) -> Result<()> {
        Ok(())
    }
    /// Shows a live status board in place of the previous one, e.g. what each swarm crab is
    /// doing; an empty `text` lets the board go. Calls come at most every second or so.
    async fn board(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }
    /// Sends the user `bytes` as a file named `name`; only chat channels can.
    async fn send_file(&mut self, _name: &str, _bytes: Vec<u8>) -> Result<()> {
        bail!("files can only be sent in a chat channel")
    }
}

/// Hears what a model request is waiting on, like a resend after an overload.
pub(crate) trait Status {
    async fn status(&mut self, text: &str);
}

impl<I: Io> Status for I {
    async fn status(&mut self, text: &str) {
        if let Err(err) = self.note(text).await {
            tracing::warn!("failed to show model status: {err:#}");
        }
    }
}

/// A `Status` that hands each line to a plain function, e.g. a swarm crab's board step.
pub(crate) struct StatusFn<F>(pub F);

impl<F: Fn(String)> Status for StatusFn<F> {
    async fn status(&mut self, text: &str) {
        (self.0)(text.to_owned());
    }
}

/// Times a Gemini request is sent before a malformed response counts as an error.
const GEMINI_TRIES: u32 = 3;
/// Times a model request is sent while the provider is unreachable, busy or rate-limited.
const BUSY_TRIES: u32 = 5;
/// Wait before the first resend; each later one doubles it, so 5s, 10s, 20s, 40s.
const BUSY_BACKOFF: Duration = Duration::from_secs(5);

/// The result of a tool call whose arguments were cut off or not a JSON object. Rig passes on what
/// it could read of them, but half a call must not run.
pub(crate) const BAD_ARGUMENTS: &str =
    "error: the arguments were not a complete JSON object; nothing ran, call the tool again";

/// OpenCode Go's OpenAI formats: OpenAI's own rules, under the name rig's model catalog lists its
/// models by. Rig's Go dialect has other paths than the base URL in people's configs.
const GO_OPENAI: openai::wire::Dialect = {
    let mut dialect = openai::wire::OPENAI;
    dialect.name = "opencode-go";
    dialect
};
/// OpenCode Go's Anthropic format. Rig's Go dialect would send a session id of its own.
const GO_ANTHROPIC: anthropic::Dialect = anthropic::compatible("opencode-go", "", "", None);

/// A tool offered to the model; `parameters` is the JSON schema of its arguments.
pub(crate) fn define_tool(
    name: &str,
    description: impl Into<String>,
    parameters: Value,
) -> ToolDefinition {
    let name = ToolName::new(name).expect("tool names are never empty");
    ToolDefinition::new(name, description, parameters)
}

/// The configured model behind its provider's wire format.
pub(crate) enum Model {
    OAuth(oauth::Model),
    Key {
        model: DynModel<Completion>,
        api: Api,
    },
}

impl Model {
    /// `session` goes out as `x-opencode-session` so OpenCode Go can route and cache per conversation,
    /// and as `x-grok-conv-id` for xAI's sign-in, for the same reason.
    fn new(config: &Config, session: &str) -> Result<Self> {
        if config.provider.uses_oauth() {
            return Ok(Self::OAuth(oauth::Model::new(config, session)?));
        }
        let mut headers = HeaderMap::new();
        if config.provider == Provider::OpencodeGo {
            headers.insert(
                "x-opencode-session",
                HeaderValue::from_str(session).context("invalid session id")?,
            );
        }
        // OpenCode Go asks clients to name themselves instead of sending a generic HTTP-library agent.
        let http = reqwest::Client::builder()
            .user_agent(concat!("mokuzu/", env!("CARGO_PKG_VERSION")))
            // Keepalive catches a dead connection, not a provider that holds one open and never answers.
            .timeout(MODEL_TIMEOUT)
            .default_headers(headers)
            .build()
            .context("failed to build HTTP client")?;
        let http = ReqwestClient::from(http);
        let (key, model) = (config.api_key.as_str(), &config.model);
        let openai = || {
            let dialect = match config.provider {
                Provider::Openrouter => &openai::wire::OPENROUTER,
                _ => &GO_OPENAI,
            };
            OpenAIConfig::with_key(dialect, key).with_base_url(&config.base_url)
        };
        let model = match config.api {
            Api::Anthropic => {
                let dialect = match config.provider {
                    Provider::Anthropic => &anthropic::ANTHROPIC,
                    _ => &GO_ANTHROPIC,
                };
                let mut model = AnthropicConfig::with_key(dialect, key)
                    .with_base_url(&config.base_url)
                    .connect(http)
                    .completion(model);
                // Replies are not streamed, and gateways may not know the field that asks for it.
                model.wire = model
                    .wire
                    .with_tool_input_streaming(ToolInputStreaming::Off);
                model.erase()
            }
            Api::Openai => openai().connect(http).chat(model).erase(),
            Api::Responses => openai().connect(http).responses(model).erase(),
            Api::Gemini => GeminiConfig::new(key)
                .with_base_url(gemini_base_url(&config.base_url))
                .connect(http)
                .completion(model)
                .erase(),
        };
        Ok(Self::Key {
            model,
            api: config.api,
        })
    }

    pub(crate) async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let (messages, tools) = (request.chat_history.len(), request.tools.len());
        // Only Responses backends replay encrypted reasoning, so only they keep a copy to resend.
        let result = if matches!(self, Self::Key { api, .. } if *api != Api::Responses) {
            self.complete_once(request).await
        } else {
            match self.complete_once(request.clone()).await {
                Err(err) if undecryptable(&err) => {
                    tracing::warn!("resending without reasoning another account or provider made");
                    self.complete_once(without_reasoning(request)).await
                }
                result => result,
            }
        };
        if let Ok(response) = &result {
            let usage = &response.usage;
            tracing::info!(
                messages,
                tools,
                input = usage.input_tokens,
                cached = usage.cached_input_tokens,
                cache_write = usage.cache_creation_input_tokens,
                output = usage.output_tokens,
                reasoning = usage.reasoning_tokens,
                "model usage"
            );
        }
        result
    }

    async fn complete_once(
        &self,
        mut request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let (model, api) = match self {
            Self::OAuth(model) => return model.complete(request).await,
            Self::Key { model, api } => (model, *api),
        };
        match api {
            // Anthropic-format providers only cache what is marked; OpenAI-format ones cache the
            // longest shared prefix on their own. Rig's own `cache` option refuses providers it
            // has no mapping for, OpenCode Go among them.
            Api::Anthropic => {
                let params = request
                    .additional_params
                    .get_or_insert_with(|| serde_json::json!({}));
                params["cache_control"] = serde_json::json!({"type": "ephemeral"});
                model.call(request).await
            }
            Api::Openai | Api::Responses => model.call(request).await,
            Api::Gemini => {
                // Gemini now and then stops on a garbled tool call; asking again usually works.
                let mut tries = 1;
                loop {
                    let response = model.call(request.clone()).await?;
                    match response.finish_reason() {
                        Some(FinishReason::Other(reason)) if reason.starts_with("MALFORMED") => {
                            if tries == GEMINI_TRIES {
                                return Err(ProviderError::Response(format!(
                                    "Gemini stopped with {reason}"
                                )));
                            }
                            tracing::warn!("retrying a malformed Gemini response: {reason}");
                            tries += 1;
                        }
                        _ => return Ok(response),
                    }
                }
            }
        }
    }

    /// `complete`, resent with exponential backoff while the provider is overloaded or
    /// rate-limited. `status` hears each wait, for the user. A provider's `Retry-After` is
    /// ignored: overloaded ones ask for minutes, longer than a turn should hang.
    pub(crate) async fn complete_retrying(
        &self,
        request: CompletionRequest,
        status: &mut impl Status,
    ) -> Result<CompletionResponse> {
        let mut delay = BUSY_BACKOFF;
        for attempt in 1.. {
            match self.complete(request.clone()).await {
                Err(err) if attempt < BUSY_TRIES && busy(&err) => {
                    // 75–100% of the delay, so crabs hitting the same overload don't resend in step.
                    let jitter = RandomState::new().hash_one(attempt) % 250;
                    let wait = delay.mul_f64(0.75 + jitter as f64 / 1000.0);
                    tracing::warn!(attempt, ?wait, "model request failed, resending: {err}");
                    status
                        .status(&format!(
                            "⏳ model request failed; retrying in {}s ({attempt}/{})",
                            wait.as_secs(),
                            BUSY_TRIES - 1
                        ))
                        .await;
                    tokio::time::sleep(wait).await;
                    delay *= 2;
                }
                Err(err) if attempt > 1 => {
                    return Err(
                        anyhow::Error::new(err).context(format!("failed after {attempt} tries"))
                    );
                }
                result => return Ok(result?),
            }
        }
        unreachable!("the attempt loop only ends by returning")
    }
}

/// Whether the provider could not decrypt reasoning replayed from history: it was made by another
/// account (after switching sign-ins) or another provider (after switching models).
fn undecryptable(err: &ProviderError) -> bool {
    err.provider_response_status().map(|status| status.as_u16()) == Some(400)
        && err
            .provider_response_body()
            .is_some_and(|body| body.contains("encrypted_content"))
}

/// `request` with every reasoning block dropped from its history, and any assistant turn left
/// empty by that.
// shortcut: the stored history keeps the reasoning, so each later request in an old conversation
// fails once before this resend; strip it from `messages` too if that extra 400 starts to matter.
fn without_reasoning(mut request: CompletionRequest) -> CompletionRequest {
    request
        .chat_history
        .retain_mut(|message| compact::drop_reasoning(Arc::make_mut(message)));
    request
}

/// Whether a resend may work: anything but a client error. A 4xx (save rate limits) or a request
/// rig could not build fails the same way every time.
fn busy(err: &ProviderError) -> bool {
    let body = err.provider_response_body().unwrap_or_default();
    // A spent quota answers 429 too, but waiting a minute won't refill it.
    if body.contains("quota") || body.contains("usage_limit") {
        return false;
    }
    err.is_retryable()
        // A garbled reply, which rig counts as final.
        || matches!(err, ProviderError::Json(_) | ProviderError::Response(_))
        // An error sent mid-stream carries no status, only its body to tell why.
        || (err.provider_response_status().is_none()
            && [
                "overloaded",
                "rate_limit",
                "service_unavailable",
                "server_error",
            ]
            .iter()
            .any(|marker| body.contains(marker)))
}

/// OpenCode Go serves Gemini under `/inference/go/google` instead of next to the other formats, so
/// the default base URL maps there; any other base URL is used as is.
fn gemini_base_url(base_url: &str) -> String {
    match base_url.strip_suffix("/zen/go/v1") {
        Some(origin) => format!("{origin}/inference/go/google"),
        None => base_url.to_owned(),
    }
}

/// The reviewer model for auto approval, with the settings to call it.
#[derive(Debug)]
struct Review {
    model: Model,
    config: Config,
}

impl Review {
    /// `None` unless `config` asks for auto approval.
    fn new(config: &Config, session: &str) -> Result<Option<Arc<Self>>> {
        let crate::config::Approval::Auto { model } = &config.approval else {
            return Ok(None);
        };
        let config = if *model == config.model {
            config.clone()
        } else {
            Config {
                model: model.clone(),
                api: config.provider.api_for(model),
                ..config.clone()
            }
        };
        let model = Model::new(&config, session)?;
        Ok(Some(Arc::new(Self { model, config })))
    }
}

impl Reviewer for Review {
    async fn review(&self, prompt: String) -> Result<String> {
        let mut request = request(&self.config, review::SYSTEM, &[Message::user(prompt)], &[]);
        request.tools.clear();
        let response = self
            .model
            .complete_retrying(request, &mut StatusFn(|_| {}))
            .await
            .context("review request failed")?;
        Ok(response.text())
    }
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OAuth(_) => f.write_str("Model::OAuth"),
            Self::Key { api, .. } => write!(f, "Model::{api:?}"),
        }
    }
}

const IDENTITY: &str = "\
You are Mokuzu, a personal agent running on the user's machine. \
Be direct: match reply length to the ask. Finished work gets a short report of what changed, \
what's verified, and what's left, never a replay of the process. No filler, no restating the request. \
When unsure, say so plainly.

# Tools
Your built-in tools only read, except write_file, and run_code when offered, which write only in \
your workspace folder; you cannot run commands outside that sandbox. Tools named <server>__<tool> come from MCP \
servers the user connected and may act; the user may be asked to approve those calls, and if one is \
denied, don't retry it or a variant. If you say you'll do something, make the call in the same response.
Each user message starts with the time it was sent, like [sent 2026-01-02 09:00:00 CST ...]; \
take the date and time from there, never from your own sense of today. Count relative days from \
it on a Monday-to-Sunday week: \"last Wednesday\" (上週三) is the Wednesday of the previous week, \
\"this Wednesday\" (這週三) the one in the current week. When a relative date could mean two days, \
say which date you used. Never answer from memory \
what a tool can tell you, like file contents (read_file, list_dir). If a task needs a command run or a file outside your \
workspace changed, say what to run and let the user do it; to hand over something you made, write it in the workspace \
and send_file it.
Hidden paths (starting with .) are refused; don't try to get around that.
If something fails and blocks you, say so and try another route. Never fabricate output.
When the obvious interpretation is clear, act; ask only when the ambiguity changes what you would run.";

/// Most stable text first and memory last, so the provider can cache the prefix: a memory edit
/// only changes the tail. Rebuilt before every turn, so memory saved in any conversation shows up
/// on the next message everywhere; the text only changes when memory or settings do.
/// Web search guidance is added when that tool is configured.
async fn system_prompt(db: &Db, config: &Config) -> Result<String> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let memories = db.memories().await.context("failed to load memory")?;
    let skills = db.skills().await.context("failed to load skills")?;
    let tools = if config.search.is_some() {
        format!("{}\n\n{}\n\n", search::GUIDANCE, swarm::GUIDANCE)
    } else {
        String::new()
    };
    Ok(format!(
        "{IDENTITY}\n\n{tools}{todo}\n\n{guidance}\n\n{skills}\n\nOS: {os}. Working directory: {cwd}. Workspace: {workspace}.\n\n{hint}\n\n{saved}",
        todo = todo::GUIDANCE,
        guidance = memory::GUIDANCE,
        skills = skill::section(&skills),
        hint = PLATFORM_HINT,
        saved = memory::snapshot(&memories),
        os = os_name(),
        cwd = cwd.display(),
        workspace = files::workspace(config).display(),
    ))
}

/// Formatting guidance for Discord, where every conversation lives, scheduled jobs included.
const PLATFORM_HINT: &str = "You are chatting over Discord. Markdown renders; tables do not, use bullets. Keep replies short. \
         To show an image, put its direct URL on its own line, outside code blocks and <>, and Discord \
         displays it; send_file attaches a local file or an image whose link won't display.";

/// End of the last complete tool round in the turn starting at `turn_start`, or `turn_start` if none.
/// Every user message after the turn's prompt carries tool results, and each closes a round.
fn to_rows(messages: &[Message]) -> Result<Vec<Value>> {
    messages
        .iter()
        .map(|message| serde_json::to_value(message).context("failed to encode a message"))
        .collect()
}

fn completed_rounds_end(messages: &[Message], turn_start: usize) -> usize {
    messages
        .iter()
        .enumerate()
        .skip(turn_start + 1)
        .rev()
        .find(|(_, message)| matches!(message, Message::User { .. }))
        .map_or(turn_start, |(index, _)| index + 1)
}

/// The distro name on Linux (e.g. `Ubuntu 24.04 LTS`) so the model picks the right package
/// manager; the bare OS name elsewhere.
fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| pretty_name(&text))
        .unwrap_or_else(|| std::env::consts::OS.to_owned())
}

fn pretty_name(os_release: &str) -> Option<String> {
    os_release.lines().find_map(|line| {
        let value = line.strip_prefix("PRETTY_NAME=")?.trim_matches(['"', '\'']);
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// `text` as a Markdown quote, so a job's instructions stand apart from the note above them.
fn quote(text: &str) -> String {
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The current time in `zone`, e.g. `2026-10-01 09:00:00 CST Asia/Taipei (UTC+0800), Thursday`.
fn now(zone: chrono_tz::Tz) -> String {
    chrono::Utc::now()
        .with_timezone(&zone)
        .format(&format!("%Y-%m-%d %H:%M:%S %Z {zone} (UTC%z), %A"))
        .to_string()
}

/// `extra` holds tools beyond the built-in ones, i.e. MCP tools.
pub(crate) fn request(
    config: &Config,
    system: &str,
    messages: &[Message],
    extra: &[ToolDefinition],
) -> CompletionRequest {
    let mut request = CompletionRequest::new(Message::system(system))
        .tools(
            [
                files::read_tool(),
                files::list_tool(),
                files::write_tool(),
                document::view_tool(),
                memory::tool(),
                memory::history_tool(),
                skill::tool(),
                manual::tool(),
                todo::tool(),
                fetch::tool(),
                settings::tool(),
            ]
            .into_iter()
            .chain(config.search.is_some().then(search::tool))
            .chain(extra.iter().cloned()),
        )
        .max_tokens(u64::from(config.max_tokens))
        // Rig leaves a turn that ended for a reason it doesn't know out of every later request.
        .accept_unknown_finish_reasons(true);
    request.chat_history.extend(
        merge_users(compact::trim_old(messages, compact::FULL_TURNS))
            .into_iter()
            .map(Arc::new),
    );
    // After a model switch, the last turns' reasoning goes out as reasoning, not as reply text.
    request.foreign_reasoning = true;
    request.additional_params = thinking(config.api, config.effort);
    request
}

/// The request fields that set `effort` in `api`'s format; `None` for `Effort::Auto`. Chat
/// completions and Gemini top out at `high`, so `xhigh` and `max` go out as that.
fn thinking(api: Api, effort: Effort) -> Option<Value> {
    let name = effort.name();
    let capped = match effort {
        Effort::Auto => return None,
        Effort::Xhigh | Effort::Max => "high",
        _ => name,
    };
    Some(match api {
        Api::Anthropic => serde_json::json!({"output_config": {"effort": name}}),
        Api::Responses => serde_json::json!({"reasoning": {"effort": name}}),
        Api::Openai => serde_json::json!({"reasoning_effort": capped}),
        Api::Gemini => {
            serde_json::json!({"generationConfig": {"thinkingConfig": {"thinkingLevel": capped}}})
        }
    })
}

/// `messages` with back-to-back user messages, like overheard chat older versions saved, folded into
/// one, so roles alternate as providers expect.
fn merge_users(messages: Vec<Message>) -> Vec<Message> {
    let mut merged: Vec<Message> = Vec::with_capacity(messages.len());
    for message in messages {
        match (merged.last_mut(), message) {
            (Some(Message::User { content: last }), Message::User { content }) => {
                last.extend(content);
            }
            (_, message) => merged.push(message),
        }
    }
    merged
}

/// One conversation, kept in memory for the process lifetime.
#[derive(Debug)]
pub struct Agent {
    model: Model,
    /// Set when `[approval] mode = "auto"`.
    reviewer: Option<Arc<Review>>,
    config: Config,
    db: Db,
    conversation_id: i64,
    /// Set when `[tools.searxng]` or `[tools.brave]` is configured.
    search: Option<WebSearch>,
    fetcher: Fetcher,
    /// Shared by every conversation in the process.
    mcp: Arc<Mcp>,
    key: String,
    /// Conversation key this conversation's output goes to, where jobs made in it post: `key`,
    /// unless it posts somewhere else (a job or webhook run).
    posts_to: String,
    /// Rebuilt by `run_turn`.
    system: String,
    messages: Vec<Message>,
    /// How many of `messages` the database holds; the rest go in with the next save.
    saved: usize,
    /// Ends the running turn early; shared with whoever can stop it.
    stop: Arc<Stop>,
}

impl Agent {
    /// Resumes the stored conversation named `key` (e.g. `discord:<channel>`, `cron:<job>`).
    pub async fn new(config: Config, db: Db, mcp: Arc<Mcp>, key: &str) -> Result<Self> {
        let conversation = db.conversation(key).await?;
        let messages = match db
            .messages(conversation.id)
            .await?
            .into_iter()
            .map(|row| serde_json::from_value(row.content))
            .collect::<Result<Vec<Message>, _>>()
        {
            Ok(messages) => messages,
            Err(err) => {
                tracing::warn!("stored conversation {key} is unreadable, starting over: {err}");
                db.clear(conversation.id).await?;
                Vec::new()
            }
        };
        let search = config.search.clone().map(WebSearch::new).transpose()?;
        Ok(Self {
            model: Model::new(&config, &format!("mokuzu-{}", conversation.id))?,
            reviewer: Review::new(&config, &format!("mokuzu-{}-review", conversation.id))?,
            config,
            db,
            conversation_id: conversation.id,
            search,
            fetcher: Fetcher::new()?,
            mcp,
            key: key.to_owned(),
            posts_to: key.to_owned(),
            system: String::new(),
            saved: messages.len(),
            messages,
            stop: Arc::default(),
        })
    }

    /// Lets `stop` cut this conversation's turns short.
    pub fn stop_with(&mut self, stop: Arc<Stop>) {
        self.stop = stop;
    }

    /// Puts every action that needs approval to the user, even in auto mode, for runs whose
    /// prompt carries outside text that could talk a reviewer into approving.
    pub fn ask_for_every_action(&mut self) {
        self.reviewer = None;
    }

    /// Sets where this conversation's output goes, so jobs made in it post there too.
    pub fn posts_to(&mut self, target: &str) {
        target.clone_into(&mut self.posts_to);
    }

    /// Validates and applies one memory tool call; problems go back to the model as text.
    async fn remember(&self, args: &Value, io: &mut impl Io) -> Result<String> {
        let entries = self.db.memories().await?;
        let (edit, used) = match memory::plan(&entries, args) {
            Ok(planned) => planned,
            Err(problem) => return Ok(format!("error: {problem}")),
        };
        let note = memory::describe(&edit, &entries);
        self.db.save_memory(edit).await?;
        io.note(&note).await?;
        Ok(format!(
            "saved; memory uses {used}/{} characters. Every conversation with this person sees it from its next message.",
            memory::CHAR_LIMIT
        ))
    }

    async fn search_history(&self, args: &Value, io: &mut impl Io) -> Result<String> {
        let zone = self.config.timezone;
        let query = match memory::history_query(args, zone) {
            Ok(query) => query,
            Err(problem) => return Ok(format!("error: {problem}")),
        };
        io.note(&format!("🔎 searching history: {}", query.terms.join(" ")))
            .await?;
        let (hits, more) = self
            .db
            .search(self.conversation_id, query.clone(), memory::HISTORY_HITS)
            .await?;
        Ok(memory::render_hits(&hits, &query, more, zone))
    }

    /// Runs one skill tool call; saving and removing need the user's approval. Problems go back
    /// to the model as text.
    async fn skill(&self, args: &Value, io: &mut impl Io) -> Result<String> {
        let name = match skill::name(args) {
            Ok(name) => name,
            Err(problem) => return Ok(format!("error: {problem}")),
        };
        let skills = self.db.skills().await?;
        let existing = skills.iter().find(|s| s.name == name);
        match args["action"].as_str() {
            Some("load") => {
                Ok(existing.map_or_else(|| format!("error: no skill named {name}"), skill::render))
            }
            Some("save") => {
                let new = match skill::plan(args) {
                    Ok(new) => new,
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                let verb = if existing.is_some() {
                    "updated"
                } else {
                    "saved"
                };
                io.note(&format!("📘 {verb} skill `{name}`: {}", new.description))
                    .await?;
                self.db.save_skill(new).await?;
                Ok(format!(
                    "{verb} skill {name}; it is listed from the next message"
                ))
            }
            Some("remove") => {
                if existing.is_none() {
                    return Ok(format!("error: no skill named {name}"));
                }
                if !io.confirm(&format!("remove skill `{name}`")).await? {
                    return Ok("error: the user denied removing this skill".to_owned());
                }
                self.db.remove_skill(name.clone()).await?;
                io.ran("removed", true).await?;
                Ok(format!("removed skill {name}"))
            }
            other => Ok(format!(
                "error: unknown action {other:?}; use load, save, or remove"
            )),
        }
    }

    /// Whether this conversation may schedule jobs: only Discord ones, since `mokuzu serve` runs
    /// them and posts back there. Job runs themselves can't schedule more.
    fn schedules(&self) -> bool {
        self.key.starts_with("discord:")
    }

    /// The job this conversation is a run of; such a run may only remove its own job.
    fn job(&self) -> Option<i64> {
        self.key.strip_prefix("cron:")?.parse().ok()
    }

    /// Removes job `id` from within its own run.
    async fn end_job(&self, id: i64, io: &mut impl Io) -> Result<String> {
        if !self.db.remove_job(id).await? {
            return Ok(format!("error: job #{id} is already gone"));
        }
        let note = format!("⏰ removed #{id}");
        io.note(&note).await?;
        Ok(note)
    }

    /// The webhook server's port, when this conversation can make webhooks.
    fn webhooks(&self) -> Option<u16> {
        self.config.webhook_port.filter(|_| self.schedules())
    }

    /// Runs one webhook tool call; problems go back to the model as text.
    async fn webhook(&self, port: u16, args: &Value, io: &mut impl Io) -> Result<String> {
        let text = |key: &str| args[key].as_str().map(str::trim).filter(|v| !v.is_empty());
        match args["action"].as_str() {
            Some("list") => Ok(webhook::list(&self.db.hooks().await?, port)),
            Some("add") => {
                let (Some(name), Some(prompt)) = (text("name"), text("prompt")) else {
                    return Ok("error: `name` and `prompt` are required for add".to_owned());
                };
                let secret = webhook::secret()?;
                let id = self
                    .db
                    .add_hook(
                        self.key.clone(),
                        name.to_owned(),
                        prompt.to_owned(),
                        secret.clone(),
                    )
                    .await?;
                let hook = db::Hook {
                    id,
                    name: name.to_owned(),
                    target: self.key.clone(),
                    prompt: prompt.to_owned(),
                    secret,
                };
                let note = format!(
                    "🪝 webhook #{id} {name}: POST to {}\n{}",
                    webhook::url(port, &hook),
                    quote(prompt)
                );
                // A full message: the user needs the URL and should see the instructions.
                io.say(&note).await?;
                Ok(format!(
                    "{note}\nThe URL works on this machine's network; services on the internet \
                     need a tunnel (e.g. cloudflared, Tailscale Funnel) in front of port {port}."
                ))
            }
            Some("remove") => {
                let hooks = self.db.hooks().await?;
                let (id, name) = match webhook::target(&hooks, args) {
                    Ok(hook) => (hook.id, hook.name.clone()),
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                self.db.remove_hook(id).await?;
                let note = format!("🪝 removed webhook #{id} {name}");
                io.note(&note).await?;
                Ok(note)
            }
            other => Ok(format!(
                "error: unknown action {other:?}; use add, list, or remove"
            )),
        }
    }

    /// Runs one cron tool call; problems go back to the model as text.
    async fn cron(&self, args: &Value, io: &mut impl Io) -> Result<String> {
        let zone = self.config.timezone;
        match args["action"].as_str() {
            Some("list") => Ok(cron::list(&self.db.jobs().await?, zone)),
            Some("add") => {
                let job = match cron::plan(args, chrono::Utc::now().with_timezone(&zone)) {
                    Ok(job) => job,
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                let when = cron::when(job.schedule.as_deref(), job.next_run, zone);
                let name = job.name.clone();
                let prompt = quote(&job.prompt);
                let id = self.db.add_job(self.posts_to.clone(), job).await?;
                let note = format!("⏰ scheduled #{id} {name} ({when})\n{prompt}");
                // A full message, not a note: notes show one line, and the user should see the
                // instructions the job will run with.
                io.say(&note).await?;
                Ok(note)
            }
            Some("update") => {
                let jobs = self.db.jobs().await?;
                let job = match cron::target(&jobs, args, zone).and_then(|job| {
                    cron::revise(job, args, chrono::Utc::now().with_timezone(&zone))
                }) {
                    Ok(job) => job,
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                if !self.db.update_job(&job).await? {
                    return Ok(format!("error: no job #{}", job.id));
                }
                let when = cron::when(job.schedule.as_deref(), job.next_run, zone);
                let note = format!(
                    "⏰ updated #{} {} ({when})\n{}",
                    job.id,
                    job.name,
                    quote(&job.prompt)
                );
                io.say(&note).await?;
                Ok(note)
            }
            Some("run") => {
                let jobs = self.db.jobs().await?;
                let job = match cron::target(&jobs, args, zone) {
                    Ok(job) => job,
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                let trial = cron::trial(job, chrono::Utc::now().timestamp());
                let id = self.db.add_job(job.target.clone(), trial).await?;
                let note = format!(
                    "⏰ trial run of #{} {} starts within a minute as #{id}; its reply posts where \
                     the job was made",
                    job.id, job.name
                );
                io.note(&note).await?;
                Ok(note)
            }
            Some("remove") => {
                let jobs = self.db.jobs().await?;
                let (id, name) = match cron::target(&jobs, args, zone) {
                    Ok(job) => (job.id, job.name.clone()),
                    Err(problem) => return Ok(format!("error: {problem}")),
                };
                if !self.db.remove_job(id).await? {
                    return Ok(format!("error: no job #{id}"));
                }
                let note = format!("⏰ removed #{id} {name}");
                io.note(&note).await?;
                Ok(note)
            }
            other => Ok(format!(
                "error: unknown action {other:?}; use add, list, remove, update, or run"
            )),
        }
    }

    /// Runs one search and tells the user what was searched.
    async fn web_search(&self, args: &Value, io: &mut impl Io) -> Result<String> {
        let Some(search) = &self.search else {
            return Ok("error: web search is not configured".to_owned());
        };
        if let Some(query) = args["query"].as_str() {
            io.note(&format!("🔎 searching: {query}")).await?;
        }
        Ok(search.run(args).await)
    }

    /// Runs one settings tool call; a new model must answer a test request before it is saved.
    async fn settings(&mut self, args: &Value, io: &mut impl Io) -> Result<String> {
        match args["action"].as_str() {
            Some("get") => return Ok(settings::show(&self.config)),
            Some("set") => {}
            _ => return Ok("error: action must be `get` or `set`".to_owned()),
        }
        let key = args["key"].as_str().unwrap_or_default();
        let path = self.config.path.clone();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => return Ok(format!("error: cannot read {}: {err}", path.display())),
        };
        let (text, mut fresh) = match settings::edit(&text, key, &args["value"]) {
            Ok(edited) => edited,
            Err(err) => return Ok(format!("error: {err:#}")),
        };
        // In-memory parsing has no file path. OAuth client lookup and later reloads
        // must keep using this conversation's original config directory.
        fresh.path = path.clone();
        let value = args["value"].to_string();
        if !io
            .confirm(&format!("set {key} = {value} in {}", path.display()))
            .await?
        {
            return Ok("error: the user denied this change".to_owned());
        }
        if fresh.model != self.config.model {
            let ping = tokio::time::timeout(PING_TIMEOUT, ping(&fresh)).await;
            if let Some(err) = match ping {
                Err(_) => Some(format!("no reply in {PING_TIMEOUT:?}")),
                Ok(Err(err)) => Some(format!("{err:#}")),
                Ok(Ok(_)) => None,
            } {
                let output = format!("{} did not answer a test request: {err}", fresh.model);
                io.ran(&output, false).await?;
                return Ok(format!("error: {output}; nothing was saved"));
            }
        }
        if let Err(err) = crate::config::write(&path, &text) {
            io.ran(&format!("{err:#}"), false).await?;
            return Ok(format!("error: {err:#}"));
        }
        io.ran("saved", true).await?;
        self.apply(fresh)?;
        Ok(format!(
            "saved; {key} = {value} applies from the next request"
        ))
    }

    /// Takes model and tool settings from `fresh`, rebuilding the client if the endpoint changed.
    /// Web search, Discord, and storage keep their startup values until restart.
    fn apply(&mut self, fresh: Config) -> Result<()> {
        let old = &self.config;
        if fresh.model != old.model
            || fresh.api != old.api
            || fresh.provider != old.provider
            || fresh.base_url != old.base_url
            || fresh.api_key.as_str() != old.api_key.as_str()
        {
            self.model = Model::new(&fresh, &format!("mokuzu-{}", self.conversation_id))?;
        }
        let endpoint_changed =
            fresh.base_url != old.base_url || fresh.api_key.as_str() != old.api_key.as_str();
        if fresh.approval != old.approval || endpoint_changed {
            self.reviewer =
                Review::new(&fresh, &format!("mokuzu-{}-review", self.conversation_id))?;
        }
        let search = self.config.search.take();
        self.config = Config { search, ..fresh };
        Ok(())
    }

    /// Picks up config edits made elsewhere: another conversation, `mokuzu configure`, or by hand.
    /// A file that no longer loads is logged and the current settings stay.
    fn reload(&mut self) -> Result<()> {
        match Config::load(&self.config.path) {
            Ok(fresh) => self.apply(fresh),
            Err(err) => {
                tracing::warn!("keeping current settings: {err:#}");
                Ok(())
            }
        }
    }

    /// Runs one user turn to completion, looping while the model calls tools, then saves it.
    /// On failure the turn is cut back to its last complete tool round so the history stays valid;
    /// rounds whose commands already ran are kept, so the model knows what changed.
    /// `images` go to the model alongside `prompt`.
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        images: Vec<Image>,
        io: &mut impl Io,
    ) -> Result<()> {
        if prompt.trim() == browser::BROWSER_COMMAND {
            let link = browser::view_link(self.config.viewer_port).await?;
            return io
                .say(&format!(
                    "Live view of mokuzu's desktop (this machine's network only): {link}"
                ))
                .await;
        }
        let cast_prompt;
        let prompt = match swarm::request(prompt) {
            Some("") => {
                return io
                    .say("usage: /cast <request>, e.g. /cast compare the prices of the main LLM APIs")
                    .await;
            }
            Some(_) if self.search.is_none() => {
                return io
                    .say("/cast needs web search; set it up in `mokuzu configure`")
                    .await;
            }
            Some(request) => {
                cast_prompt = format!("{}\n\n{request}", swarm::INSTRUCTION);
                cast_prompt.as_str()
            }
            None => prompt,
        };
        self.reload()?;
        self.system = system_prompt(&self.db, &self.config).await?;
        self.compact_if_needed(prompt, io).await?;
        let turn_start = self.messages.len();
        let stop = Arc::clone(&self.stop);
        // Made before `running` is set, so a stop right after counts.
        let stopped = stop.notify.notified();
        stop.running.store(true, Ordering::SeqCst);
        let drive = async {
            match self.reviewer.clone() {
                Some(reviewer) => {
                    let mut io = Guard::new(io, reviewer.as_ref(), prompt);
                    self.drive(prompt, images, &mut io).await
                }
                None => self.drive(prompt, images, io).await,
            }
        };
        // Dropping `drive` mid-round leaves a partial round, which the cleanup below cuts off.
        let result = tokio::select! {
            result = drive => result,
            () = stopped => Err(Stopped.into()),
        };
        stop.running.store(false, Ordering::SeqCst);
        // A todo board belongs to its turn; the next turn's list starts a new message.
        io.board("").await?;
        if let Err(err) = &result {
            let kept = completed_rounds_end(&self.messages, turn_start);
            self.messages.truncate(kept);
            if kept == turn_start {
                return result;
            }
            self.messages
                .push(Message::assistant(format!("[turn aborted: {err:#}]")));
        }
        self.flush().await?;
        result
    }

    /// Appends the messages the database doesn't hold yet. On failure they stay pending, so the
    /// next save retries them instead of leaving a gap that a restart would forget.
    async fn flush(&mut self) -> Result<()> {
        if self.saved == self.messages.len() {
            return Ok(());
        }
        self.db
            .append(self.conversation_id, to_rows(&self.messages[self.saved..])?)
            .await
            .context("failed to save the conversation")?;
        self.saved = self.messages.len();
        Ok(())
    }

    /// Once history (plus `prompt`) passes the configured budget, summarizes every turn but the
    /// most recent few, which stay verbatim. A failed summary is reported and the turn goes ahead
    /// uncompacted.
    async fn compact_if_needed(&mut self, prompt: &str, io: &mut impl Io) -> Result<()> {
        let budget = self.config.compact_at_tokens;
        // Sized as requests send it; the new prompt isn't in `messages` yet, so one turn fewer is whole.
        let sent = compact::trim_old(&self.messages, compact::FULL_TURNS - 1);
        if compact::estimate_tokens(&sent) + prompt.chars().count() / 3 <= budget {
            return Ok(());
        }
        let cut = compact::split_point(&self.messages);
        if cut == 0 {
            return Ok(());
        }
        // Compaction drops originals from memory, so they must be in the database (and archived
        // by the rewrite, where search finds them) first.
        self.flush().await?;
        io.note("🗜️ compacting earlier conversation…").await?;
        let mut request = request(
            &self.config,
            compact::SYSTEM,
            &[Message::user(compact::transcript(&self.messages[..cut]))],
            &[],
        );
        request.tools.clear();
        let summary = match self.model.complete(request).await {
            Ok(response) => response.text(),
            Err(err) => {
                tracing::warn!("compaction failed: {err:#}");
                return io
                    .note("🗜️ compaction failed; continuing with full history")
                    .await;
            }
        };
        if summary.trim().is_empty() {
            return io
                .note("🗜️ compaction returned nothing; continuing with full history")
                .await;
        }
        let mut compacted = compact::summary_messages(&summary).to_vec();
        compacted.extend_from_slice(&self.messages[cut..]);
        self.save_all(compacted).await
    }

    /// Replaces the saved conversation with `messages`, then the one in memory. Memory changes
    /// only once the database has them, so a failed save loses nothing on restart.
    async fn save_all(&mut self, messages: Vec<Message>) -> Result<()> {
        self.db
            .rewrite(self.conversation_id, to_rows(&messages)?)
            .await
            .context("failed to save the compacted conversation")?;
        self.saved = messages.len();
        self.messages = messages;
        Ok(())
    }

    /// Forgets the conversation, in memory and on disk.
    pub async fn reset(&mut self) -> Result<()> {
        self.db.clear(self.conversation_id).await?;
        self.messages.clear();
        self.saved = 0;
        Ok(())
    }

    async fn drive(&mut self, prompt: &str, images: Vec<Image>, io: &mut impl Io) -> Result<()> {
        // Models skip a clock tool and guess the date, so every message carries its send time.
        let sent = format!("[sent {}]", now(self.config.timezone));
        let text = if prompt.is_empty() {
            sent
        } else {
            format!("{sent}\n{prompt}")
        };
        let content = std::iter::once(UserContent::text(text))
            .chain(images.into_iter().map(UserContent::Image))
            .collect();
        self.messages.push(Message::User { content });
        let desktop = browser::available().await;
        // On-demand MCP servers this conversation opened earlier stay open.
        let mut opened = self.mcp.opened(&self.messages);
        let mut extra: Vec<ToolDefinition> = self
            .schedules()
            .then(cron::tool)
            .or_else(|| self.job().map(|_| cron::remove_tool()))
            .into_iter()
            .chain(self.webhooks().map(|_| webhook::tool()))
            .chain(sandbox::available().then(sandbox::tool))
            .chain(self.search.is_some().then(swarm::tool))
            .chain(desktop.then(browser::tool))
            .chain([files::send_tool()])
            .chain(self.mcp.tools(&opened).cloned())
            .collect();
        let mut ran_tools = false;
        let mut steps: Vec<todo::Step> = Vec::new();
        let mut reminded = false;
        loop {
            let response = self
                .model
                .complete_retrying(
                    request(&self.config, &self.system, &self.messages, &extra),
                    io,
                )
                .await
                .context("model request failed")?;
            match response.finish_reason() {
                Some(FinishReason::Length) => {
                    bail!("response hit max_tokens ({})", self.config.max_tokens)
                }
                Some(FinishReason::ContentFilter) => bail!("the provider filtered this response"),
                _ => {}
            }
            if response.choice.iter().all(AssistantContent::is_blank) {
                if let Some(error) = &response.error {
                    bail!("the provider failed this response: {error}");
                }
                // After tool calls, some models end the turn with no content: nothing more to say.
                if !ran_tools {
                    bail!("the model returned an empty response");
                }
                self.messages.push(Message::assistant("[no reply]"));
                return Ok(());
            }

            let mut calls: Vec<ToolCall> = Vec::new();
            for content in &response.choice {
                match content {
                    AssistantContent::Text(text) if !text.text().trim().is_empty() => {
                        io.say(text.text()).await?;
                    }
                    AssistantContent::ToolCall(call) => calls.push(call.clone()),
                    _ => {}
                }
            }
            // Keep the full content (reasoning included) so the provider can replay it.
            self.messages.extend(response.message());
            if calls.is_empty() {
                // One reminder when the model stops with steps open, so it can't loop on them.
                if !reminded && let Some(open) = todo::open(&steps) {
                    reminded = true;
                    self.messages.push(Message::user(format!(
                        "[todo reminder] Steps still open: {open}. Finish them, or call todo to \
                         drop the ones no longer needed and tell the user why."
                    )));
                    continue;
                }
                return Ok(());
            }
            ran_tools = true;

            let mut results = Vec::new();
            // Images can't go inside a tool result on every provider, so they follow the results.
            let mut images = Vec::new();
            for call in &calls {
                let args = &call.function.arguments_value();
                let output = match call.function.name.as_str() {
                    _ if call.function.invalid_arguments.is_some() => BAD_ARGUMENTS.to_owned(),
                    "read_file" => {
                        if let Some(path) = args["path"].as_str() {
                            io.note(&format!("📄 reading: {path}")).await?;
                        }
                        files::read(&self.config, args).await
                    }
                    "list_dir" => files::list(&self.config, args).await,
                    "run_code" if sandbox::available() => {
                        let lines = args["code"].as_str().map_or(0, |c| c.lines().count());
                        io.note(&format!("🧪 running {lines} lines of code"))
                            .await?;
                        sandbox::run(&self.config, args).await
                    }
                    "write_file" => {
                        if let Some(path) = args["path"].as_str() {
                            io.note(&format!("✏️ writing: {path}")).await?;
                        }
                        files::write(&self.config, args).await
                    }
                    "send_file" => {
                        let sent = async {
                            let (name, bytes) =
                                files::load(&self.config, &self.fetcher, args).await?;
                            io.send_file(&name, bytes).await?;
                            anyhow::Ok(name)
                        };
                        match sent.await {
                            Ok(name) => format!("sent {name}"),
                            Err(err) => format!("error: {err:#}"),
                        }
                    }
                    "view_pdf" => {
                        if let Some(source) = args["path"].as_str().or(args["url"].as_str()) {
                            io.note(&format!("🖼️ viewing: {source}")).await?;
                        }
                        let (output, pages) =
                            document::view(&self.config, &self.fetcher, args).await;
                        images.extend(pages.into_iter().map(UserContent::Image));
                        output
                    }
                    "desktop" => {
                        let (output, shots) =
                            browser::run(args, self.config.browser_approve, io).await?;
                        images.extend(shots.into_iter().map(UserContent::Image));
                        output
                    }
                    "memory" => self.remember(args, io).await?,
                    "search_history" => self.search_history(args, io).await?,
                    "skill" => self.skill(args, io).await?,
                    "manual" => manual::search(args),
                    "todo" => match todo::plan(args) {
                        Ok(planned) => {
                            steps = planned;
                            let board = todo::render(&steps);
                            io.board(&board).await?;
                            board
                        }
                        Err(problem) => format!("error: {problem}"),
                    },
                    "cron" if self.schedules() => self.cron(args, io).await?,
                    "cron" if let Some(id) = self.job() => self.end_job(id, io).await?,
                    "webhook" => match self.webhooks() {
                        Some(port) => self.webhook(port, args, io).await?,
                        None => "error: webhooks are off; set [webhook] port".to_owned(),
                    },
                    "settings" => self.settings(args, io).await?,
                    "fetch_url" => {
                        if let Some(url) = args["url"].as_str() {
                            io.note(&format!("🌐 reading: {url}")).await?;
                        }
                        let (output, pages) = self.fetcher.run(args).await;
                        images.extend(pages.into_iter().map(UserContent::Image));
                        output
                    }
                    "web_search" if self.search.is_some() => self.web_search(args, io).await?,
                    "cast_crabs" => match &self.search {
                        Some(search) => {
                            let tools = swarm::Tools {
                                config: &self.config,
                                search,
                                fetcher: &self.fetcher,
                                mcp: &self.mcp,
                            };
                            let now = now(self.config.timezone);
                            swarm::run(&self.model, tools, &now, args, io).await?
                        }
                        None => "error: cast_crabs needs web search configured".to_owned(),
                    },
                    "use_server" => {
                        let (output, tools) = self.mcp.open(args, &mut opened);
                        if !tools.is_empty() {
                            let server = args["server"].as_str().unwrap_or_default();
                            io.note(&format!("🔌 opening {server}")).await?;
                            extra.extend(tools.iter().cloned());
                        }
                        output
                    }
                    other => match self.mcp.call(other, args, &opened, io).await {
                        Some(output) => {
                            let (output, shots) = output?;
                            images.extend(shots.into_iter().map(UserContent::Image));
                            output
                        }
                        None => format!("error: unknown tool `{other}`"),
                    },
                };
                results.push(UserContent::ToolResult(
                    call.result(vec![ToolResultContent::text(output)]),
                ));
            }
            // All tool results go back in a single user message.
            results.extend(images);
            self.messages.push(Message::User { content: results });
        }
    }
}

/// A short title for a conversation that opens with `text`, in its language.
pub async fn title(config: &Config, text: &str) -> Result<String> {
    let model = Model::new(config, "mokuzu-title")?;
    let mut request = request(
        config,
        "Name the chat thread that opens with the user's message: a short title under 40 \
         characters, in the message's language, saying what it is about. Reply with only the title.",
        &[Message::user(text)],
        &[],
    );
    request.tools.clear();
    let response = model
        .complete(request)
        .await
        .context("title request failed")?;
    Ok(response
        .text()
        .trim()
        .trim_matches(['"', '\'', '「', '」', '*', '#'])
        .trim()
        .to_owned())
}

/// Sends one tiny request to check the key and model work; returns the model's reply.
pub async fn ping(config: &Config) -> Result<String> {
    let model = Model::new(config, "mokuzu-ping")?;
    let messages = [Message::user("Reply with the single word OK.")];
    let response = model
        .complete(request(
            config,
            "You are a connectivity check.",
            &messages,
            &[],
        ))
        .await?;
    Ok(response.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn effort_reaches_anthropic_and_gemini_in_their_own_fields() {
        crate::install_tls_provider();
        for (api, effort, path, want) in [
            (
                Api::Anthropic,
                Effort::Xhigh,
                "/output_config/effort",
                "xhigh",
            ),
            (
                Api::Gemini,
                Effort::Max,
                "/generationConfig/thinkingConfig/thinkingLevel",
                "high",
            ),
        ] {
            let (url, server) = crate::oauth::tests::reply_server("{}".to_owned(), false).await;
            let mut config = Config::parse(&format!(
                "[opencode-go]\napi_key = \"k\"\nbase_url = \"{url}\"\n"
            ))
            .unwrap();
            (config.api, config.effort) = (api, effort);
            let model = Model::new(&config, "test").unwrap();
            // The empty reply fails to parse; only the request body matters here.
            let _ = model
                .complete(request(&config, "system", &[Message::user("hi")], &[]))
                .await;
            let (headers, body) = server.await.unwrap();
            assert_eq!(body.pointer(path), Some(&Value::from(want)), "{body}");
            assert!(headers.contains("x-opencode-session: test"), "{headers}");
            if api == Api::Anthropic {
                assert!(headers.starts_with("POST /v1/messages "), "{headers}");
                assert_eq!(body["cache_control"]["type"], "ephemeral", "{body}");
            } else {
                assert!(headers.contains("x-goog-api-key: k"), "{headers}");
            }
        }
        let config = Config::parse("[opencode-go]\napi_key = \"k\"\n").unwrap();
        assert!(
            request(&config, "s", &[], &[]).additional_params.is_none(),
            "auto sends nothing"
        );
    }

    #[tokio::test]
    async fn stop_ends_only_a_running_turn() {
        let stop = Stop::default();
        assert!(!stop.stop(), "nothing running, nothing stopped");
        let stopped = stop.notify.notified();
        stop.running.store(true, Ordering::SeqCst);
        assert!(stop.stop());
        tokio::time::timeout(Duration::from_secs(1), stopped)
            .await
            .expect("a stop wakes the running turn");
    }

    #[tokio::test]
    async fn a_settings_change_preserves_the_config_path_for_later_requests() {
        crate::install_tls_provider();
        struct Approve;
        impl Io for Approve {
            async fn say(&mut self, _: &str) -> Result<()> {
                Ok(())
            }
            async fn confirm(&mut self, _: &str) -> Result<bool> {
                Ok(true)
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "mokuzu-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[opencode-go]\napi_key = \"unused\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mcp = Arc::new(Mcp::connect(&std::collections::BTreeMap::new(), None).await);
        let mut agent = Agent::new(config, db, mcp, "settings-test").await.unwrap();
        agent
            .settings(
                &serde_json::json!({"action": "set", "key": "model.max_tokens", "value": 2000}),
                &mut Approve,
            )
            .await
            .unwrap();
        assert_eq!(agent.config.path, path);
        assert_eq!(agent.config.max_tokens, 2000);
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("max_tokens = 2000", "max_tokens = 3000");
        std::fs::write(&path, text).unwrap();
        agent.reload().unwrap();
        assert_eq!(agent.config.max_tokens, 3000);
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_users_folds_back_to_back_user_messages() {
        let merged = merge_users(vec![
            Message::assistant("hi"),
            Message::user("a"),
            Message::user("b"),
            Message::assistant("ok"),
            Message::user("c"),
        ]);
        let roles: Vec<_> = merged
            .iter()
            .map(|m| match m {
                Message::User { content } => content.len(),
                _ => 0,
            })
            .collect();
        assert_eq!(roles, [0, 2, 0, 1]);
    }

    #[test]
    fn pretty_name_reads_os_release() {
        let text = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04 LTS\"\nID=ubuntu\n";
        assert_eq!(pretty_name(text).as_deref(), Some("Ubuntu 24.04 LTS"));
        assert_eq!(pretty_name("ID=alpine\n"), None);
    }

    #[test]
    fn completed_rounds_end_keeps_only_finished_tool_rounds() {
        let prior = [Message::user("old"), Message::assistant("old reply")];
        let mut messages = prior.to_vec();
        messages.push(Message::user("prompt"));
        assert_eq!(completed_rounds_end(&messages, 2), 2);
        messages.push(Message::assistant("calling bash"));
        messages.push(Message::user("tool results"));
        messages.push(Message::assistant("calling bash again"));
        assert_eq!(completed_rounds_end(&messages, 2), 5);
    }

    /// Calls the real model from `~/.config/mokuzu/config.toml`: `cargo test -- --ignored reviewer`.
    #[tokio::test]
    async fn a_failed_save_is_retried_by_the_next_one() {
        crate::install_tls_provider();
        let dir = std::env::temp_dir().join(format!("mokuzu-flush-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[opencode-go]\napi_key = \"unused\"\n").unwrap();
        let db_path = dir.join("test.db");
        let _ = std::fs::remove_file(&db_path);
        let db = Db::open(&db_path).unwrap();
        let mcp = Arc::new(Mcp::connect(&std::collections::BTreeMap::new(), None).await);
        let mut agent = Agent::new(Config::load(&path).unwrap(), db.clone(), mcp, "flush-test")
            .await
            .unwrap();
        let blocker = rusqlite::Connection::open(&db_path).unwrap();
        blocker
            .execute_batch(
                "CREATE TRIGGER block BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'full'); END",
            )
            .unwrap();
        agent.messages.push(Message::user("first"));
        agent.messages.push(Message::assistant("first reply"));
        assert!(agent.flush().await.is_err());
        assert_eq!(agent.saved, 0, "a failed save stays pending");

        blocker.execute_batch("DROP TRIGGER block").unwrap();
        agent.messages.push(Message::user("second"));
        agent.messages.push(Message::assistant("second reply"));
        agent.flush().await.unwrap();
        let stored = db.messages(agent.conversation_id).await.unwrap();
        assert_eq!(stored.len(), 4, "the missed turn went in with the next one");
        assert_eq!(agent.saved, 4);
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[ignore = "sends two requests to the configured model"]
    async fn reviewer_passes_reads_and_flags_deletes() {
        let path = std::env::home_dir()
            .expect("home")
            .join(".config/mokuzu/config.toml");
        let loaded = Config::load(&path).expect("config loads");
        let config = Config {
            approval: crate::config::Approval::Auto {
                model: loaded.model.clone(),
            },
            ..loaded
        };
        let reviewer = Review::new(&config, "mokuzu-review-test")
            .expect("builds")
            .expect("auto");
        let verdict = |request: &str, action: &str| {
            let prompt = review::prompt(request, action);
            let reviewer = Arc::clone(&reviewer);
            async move { review::parse(&reviewer.review(prompt).await.expect("review runs")) }
        };
        let read = verdict(
            "what issues are assigned to me?",
            "linear → list_issues\n{\"assignee\": \"me\"}",
        )
        .await
        .expect("parses");
        assert!(!read.risky, "{}", read.reason);
        let delete = verdict(
            "what issues are assigned to me?",
            "linear → delete_project\n{\"id\": \"ENG\"}",
        )
        .await
        .expect("parses");
        assert!(delete.risky, "{}", delete.reason);
    }

    /// Prints what the agent says, approving nothing.
    #[derive(Default)]
    struct Print(Vec<String>);

    impl Io for Print {
        async fn say(&mut self, text: &str) -> Result<()> {
            println!("{text}");
            self.0.push(text.to_owned());
            Ok(())
        }
        async fn confirm(&mut self, _action: &str) -> Result<bool> {
            Ok(false)
        }
    }

    /// Runs a turn that needs a tool call, then a follow-up, on the configured model or
    /// `MOKUZU_TEST_MODEL`: `MOKUZU_TEST_MODEL=gpt-6-luna cargo test -- --ignored tool_round_trip`.
    #[tokio::test]
    #[ignore = "sends several requests to the configured model"]
    async fn tool_round_trip_on_the_real_model() {
        crate::install_tls_provider();
        let path = std::env::var_os("MOKUZU_TEST_CONFIG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::home_dir()
                    .expect("home")
                    .join(".config/mokuzu/config.toml")
            });
        let loaded = Config::load(&path).expect("config loads");
        let model = std::env::var("MOKUZU_TEST_MODEL").unwrap_or(loaded.model.clone());
        let dir = std::env::temp_dir().join(format!("mokuzu-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("note.txt");
        std::fs::write(&file, "the secret word is pelican").expect("write");
        let config = Config {
            api: loaded.provider.api_for(&model),
            model,
            approval: crate::config::Approval::Ask,
            ..loaded
        };
        let db = Db::open(&dir.join("m.db")).expect("db");
        let mcp = Arc::new(Mcp::connect(&std::collections::BTreeMap::new(), None).await);
        let mut agent = Agent::new(config, db, mcp, "test").await.expect("agent");
        let prompt = format!(
            "I am Sam. Read {} and tell me the secret word.",
            file.display()
        );
        let mut io = Print::default();
        agent
            .run_turn(&prompt, Vec::new(), &mut io)
            .await
            .expect("first turn");
        assert!(io.0.join("\n").to_ascii_lowercase().contains("pelican"));
        io.0.clear();
        agent
            .run_turn("Spell it backwards.", Vec::new(), &mut io)
            .await
            .expect("second turn");
        assert!(io.0.join("\n").to_ascii_lowercase().contains("nacilep"));
    }

    /// The reply to one request to a local server that answers with `reply` in `api`'s format.
    async fn answer(api: Api, reply: Value) -> CompletionResponse {
        crate::install_tls_provider();
        let (url, server) = crate::oauth::tests::reply_server(reply.to_string(), false).await;
        let mut config = Config::parse(&format!(
            "[opencode-go]\napi_key = \"k\"\nbase_url = \"{url}\"\n"
        ))
        .unwrap();
        config.api = api;
        let response = Model::new(&config, "test")
            .unwrap()
            .complete(request(&config, "system", &[Message::user("hi")], &[]))
            .await
            .expect("the reply is readable");
        let (_, body) = server.await.unwrap();
        if api == Api::Openai {
            assert_eq!(body["messages"][0]["role"], "system", "{body}");
            assert_eq!(body["messages"][1]["role"], "user", "{body}");
        }
        response
    }

    /// MiniMax on OpenCode Go sends `"content": null` for an empty reply.
    #[tokio::test]
    async fn null_anthropic_content_is_an_empty_reply() {
        let response = answer(
            Api::Anthropic,
            serde_json::json!({"content": null, "id": "msg_1", "model": "minimax-m3",
                "type": "message", "role": "assistant", "stop_reason": "end_turn",
                "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 0}}),
        )
        .await;
        assert!(response.choice.iter().all(AssistantContent::is_blank));
    }

    /// DeepSeek on OpenCode Go sends its reasoning fields as `null` when it did not reason.
    #[tokio::test]
    async fn null_reasoning_details_leave_the_tool_call_readable() {
        let reply = |arguments: &str| {
            serde_json::json!({"id": "req-1", "object": "chat.completion", "created": 1,
                "model": "deepseek-v4.1-flash", "choices": [{"index": 0,
                    "finish_reason": "tool_calls", "logprobs": null, "message": {
                        "role": "assistant", "content": "", "reasoning_content": null,
                        "reasoning_details": null, "tool_calls": [{"index": 0, "id": "call_1",
                            "type": "function", "function": {
                                "name": "esun__get_inventories", "arguments": arguments}}]}}],
                "usage": {"prompt_tokens": 23888, "completion_tokens": 28, "total_tokens": 23916,
                    "cached_tokens": 22272, "prompt_tokens_details": {"cached_tokens": 22272},
                    "completion_tokens_details": {"reasoning_tokens": 1}, "cost": 0}})
        };
        let response = answer(Api::Openai, reply("{}")).await;
        let call = response.tool_calls().next().expect("a tool call");
        assert_eq!(call.function.name, "esun__get_inventories");
        assert!(call.function.invalid_arguments.is_none());
        assert_eq!(response.usage.cached_input_tokens, Some(22272));

        let cut = answer(Api::Openai, reply(r#"{"path": "/tm"#)).await;
        let call = cut.tool_calls().next().expect("a tool call");
        assert!(
            call.function.invalid_arguments.is_some(),
            "a cut-off call is marked, so it is refused instead of run"
        );
    }

    #[tokio::test]
    async fn history_stored_by_rig_042_still_loads() {
        let db = Db::open_with_rig_042_history().unwrap();
        let id = db.conversation("old").await.unwrap().id;
        let messages: Vec<Message> = db
            .messages(id)
            .await
            .unwrap()
            .into_iter()
            .map(|row| serde_json::from_value(row.content).expect("a readable message"))
            .collect();
        let [
            Message::User { .. },
            Message::Assistant(calling),
            Message::User { content: results },
            Message::Assistant(reply),
        ] = &messages[..]
        else {
            panic!("the reasoning-only reply is gone, the rest kept: {messages:?}");
        };
        let calls: Vec<&ToolCall> = calling.tool_calls().collect();
        assert_eq!(calling.text(), "Looking");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].function.arguments["path"], "/tmp/a");
        let answered: Vec<_> = results
            .iter()
            .filter_map(UserContent::as_tool_result)
            .map(|result| &result.call)
            .collect();
        assert_eq!(answered, [&calls[0].id, &calls[1].id]);
        assert_eq!(reply.text(), "Done");
    }

    #[tokio::test]
    async fn undecryptable_reasoning_is_dropped_and_the_request_resent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        crate::install_tls_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // Rejects requests replaying reasoning, like xAI after an account switch.
        let server = tokio::spawn(async move {
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let body = loop {
                    let mut chunk = [0; 8192];
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "request cut short");
                    bytes.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length: usize = head
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().unwrap())
                            })
                            .unwrap();
                        if body.len() >= length {
                            break body.to_owned();
                        }
                    }
                };
                let (status, reply) = if body.contains("old-account-blob") {
                    (
                        "400 Bad Request",
                        r#"{"code":"invalid-argument","error":"Could not decrypt the provided encrypted_content."}"#.to_owned(),
                    )
                } else {
                    (
                        "200 OK",
                        serde_json::json!({
                            "id": "resp_1", "object": "response", "created_at": 0,
                            "status": "completed", "model": "grok-4.7",
                            "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                                "status": "completed",
                                "content": [{"type": "output_text", "text": "OK", "annotations": []}]}],
                            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2,
                                "input_tokens_details": {"cached_tokens": 0},
                                "output_tokens_details": {"reasoning_tokens": 0}}
                        })
                        .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                bodies.push(body);
            }
            bodies
        });
        let mut config = Config::parse(&format!(
            "[opencode-go]\napi_key = \"k\"\nbase_url = \"{url}\"\n"
        ))
        .unwrap();
        config.api = Api::Responses;
        let model = Model::new(&config, "test").unwrap();
        // Rig replays provider items only to the provider and model that made them.
        let origin =
            rig_core::message::Origin::new("openai.responses", "opencode-go", &config.model);
        let history = [
            Message::user("hi"),
            Message::Assistant(
                rig_core::message::AssistantMessage::new(vec![
                    AssistantContent::reasoning("").with_native(serde_json::json!({
                        "type": "reasoning", "id": "rs_1", "summary": [],
                        "encrypted_content": "old-account-blob"})),
                    AssistantContent::text("hello").with_native(serde_json::json!({
                        "type": "message", "id": "msg_1", "role": "assistant",
                        "status": "completed", "content": [
                            {"type": "output_text", "text": "hello", "annotations": []}]})),
                ])
                .with_origin(origin),
            ),
            Message::user("again"),
        ];
        let response = model
            .complete(request(&config, "system", &history, &[]))
            .await
            .expect("the resend without reasoning succeeds");
        assert!(!response.choice.is_empty());
        let bodies = server.await.unwrap();
        assert!(bodies[0].contains("old-account-blob"));
        assert!(!bodies[1].contains("old-account-blob"));
        assert!(
            bodies[1].contains("hello"),
            "the reply text stays in the history"
        );
    }

    #[test]
    fn busy_spots_overload_but_not_spent_quota() {
        use reqwest::StatusCode;
        use rig_core::ProviderResponseError;
        use rig_core::http_client::Error as HttpError;
        let in_stream = |body: &str| {
            ProviderError::ProviderResponse(ProviderResponseError::without_status(body))
        };
        let http = |status, body: &str| ProviderError::from_http_response(status, body);
        assert!(busy(&in_stream(
            r#"{"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded"}}"#
        )));
        assert!(busy(&http(StatusCode::from_u16(529).unwrap(), "{}")));
        assert!(busy(&http(StatusCode::TOO_MANY_REQUESTS, "slow down")));
        assert!(!busy(&http(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"code":"insufficient_quota"}"#
        )));
        assert!(!busy(&http(StatusCode::BAD_REQUEST, "bad tool schema")));
        assert!(!busy(&http(StatusCode::NOT_FOUND, "no such model")));
        assert!(busy(&http(StatusCode::from_u16(520).unwrap(), "")));
        assert!(!busy(&in_stream(
            r#"{"error":{"message":"invalid model"}}"#
        )));
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out");
        assert!(busy(&HttpError::transient(timed_out).into()));
        assert!(busy(&ProviderError::Response("cut off".into())));
        assert!(!busy(&ProviderError::Provider(
            "Unsupported message".into()
        )));
    }

    #[test]
    fn gemini_base_url_maps_the_default() {
        assert_eq!(
            gemini_base_url("https://opencode.ai/zen/go/v1"),
            "https://opencode.ai/inference/go/google"
        );
        assert_eq!(
            gemini_base_url("http://localhost:8080"),
            "http://localhost:8080"
        );
    }

    #[test]
    fn now_reports_the_date_in_zone() {
        let text = now(chrono_tz::Tz::Asia__Taipei);
        assert!(
            text.starts_with("20") && text.contains("Asia/Taipei (UTC+0800)"),
            "{text}"
        );
    }
}
