//! Discord gateway: one agent per DM or thread. A message in a server text channel opens a new
//! thread for its conversation, unless `discord.threads` is off and the channel is the conversation. Memory is shared by every conversation. Only allow-listed
//! users are heard, and they approve actions with buttons. With `[voice]` set, `/voice` or joining one of its `channels` starts a voice call
//! (see `voice`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rig_core::message::{Image, ImageMediaType, MimeType as _};
use serenity::all::{
    Attachment, AutoArchiveDuration, ButtonStyle, ChannelId, ChannelType, Client, Command,
    CommandInteraction, CommandOptionType, ComponentInteraction, Context, CreateActionRow,
    CreateAllowedMentions, CreateAttachment, CreateButton, CreateCommand, CreateCommandOption,
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, CreateThread,
    EditMessage, EditThread, EventHandler, GatewayIntents, GuildId, Http, Interaction, Message,
    MessageId, Ready, UserId, VoiceState,
};
use serenity::async_trait;
use songbird::serenity::SerenityInit as _;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::agent::{self, Agent, Io, Stop, Stopped};
use crate::config::{Config, DiscordSection, VoiceSection};
use crate::cron::{self, Quiet};
use crate::db::{Db, Hook, Job};
use crate::document;
use crate::mcp::Mcp;
use crate::voice;
use crate::webhook;

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long a turn waits for another message before starting, so a burst is answered once.
const MERGE_QUIET: Duration = Duration::from_millis(500);
/// Longest a turn waits to merge, however fast messages keep coming.
const MERGE_CAP: Duration = Duration::from_secs(1);
/// Discord rejects messages over 2000 characters.
const MAX_MESSAGE_CHARS: usize = 1_900;
/// Reaction added to each message the bot picks up, swapped for `DONE` or `FAILED` once handled.
const RECEIVED: char = '👀';
const DONE: char = '✅';
const FAILED: char = '❌';
/// Reaction to a `/stop` with no turn running.
const NOTHING_TO_STOP: char = '💤';
/// Stops the running turn of the conversation it is sent in.
const STOP_COMMAND: &str = "/stop";
const RESTART_COMMAND: &str = "/restart";
const RUN: &str = "mokuzu:run";
const DENY: &str = "mokuzu:deny";
/// Longest status line kept; statuses are one-line summaries.
const MAX_STATUS_CHARS: usize = 200;
/// How often the scheduler looks for due jobs.
const CRON_TICK: Duration = Duration::from_secs(30);
/// How often idle threads are looked for, and how long one sits idle before it is archived.
const TIDY_EVERY: Duration = Duration::from_secs(600);
const THREAD_IDLE: Duration = Duration::from_secs(3600);
/// Discord caps thread names at 100 characters.
const MAX_THREAD_NAME_CHARS: usize = 80;
/// Anthropic rejects images over 5 MB; larger attachments are left out.
const MAX_IMAGE_BYTES: u32 = 5 * 1024 * 1024;
/// Largest text attachment read, like the `message.txt` Discord makes from a long paste.
const MAX_TEXT_BYTES: u32 = 200 * 1024;
/// Characters of a document attachment's text put in the prompt.
const MAX_DOCUMENT_CHARS: usize = 50_000;

/// What a channel's agent task receives.
#[derive(Debug)]
enum Input {
    /// A user's message, and where it lives (a thread's first message sits in the parent channel)
    /// so its reaction can be updated once handled.
    Text {
        content: String,
        /// Image and text attachments, downloaded when the turn starts.
        attachments: Vec<Attachment>,
        origin: ChannelId,
        message: MessageId,
        /// Set for a voice call's request: gets what the turn said, so the call can read it out.
        reply: Option<oneshot::Sender<String>>,
    },
    /// A Run or Deny click on the approval message `message`.
    Decision { message: MessageId, run: bool },
}

/// Connects to Discord and serves DMs until the connection fails.
pub async fn serve(mut config: Config) -> Result<()> {
    let Some(discord) = config.discord.clone() else {
        bail!("`mokuzu serve` needs a [discord] section in the config");
    };
    let voice_xai = config
        .voice
        .as_ref()
        .is_some_and(|voice| voice.provider == crate::config::VoiceProvider::Xai);
    if voice_xai || config.provider == crate::config::Provider::Xai {
        let xai = crate::oauth::Xai::shared(&config.path)?;
        tokio::spawn(Arc::clone(&xai).keep_alive());
        if let Some(voice) = config.voice.as_mut().filter(|_| voice_xai) {
            voice.xai = Some(xai);
        }
    }
    let db = Db::open(&config.database_path)?;
    // MESSAGE_CONTENT is privileged: enable it for the bot in the Developer Portal, or connecting fails.
    let mut intents = GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;
    if config.voice.is_some() {
        intents |= GatewayIntents::GUILD_VOICE_STATES;
    }
    crate::sandbox::probe().await;
    let display = crate::browser::desktop(config.browser_screen).await;
    // Up before the MCP servers start, since the robot's tools are one of them.
    let stackchan = match (&config.stackchan, &config.voice) {
        (Some(section), Some(voice)) => {
            let tools = config.database_path.with_file_name("stackchan-tools.json");
            let server =
                crate::stackchan::listen(section.clone(), voice.clone(), db.clone(), tools);
            Some((server.await?, ChannelId::new(section.channel)))
        }
        _ => None,
    };
    let mcp = Arc::new(Mcp::connect(&config.mcp_servers(), display.as_deref()).await);
    let token = discord.token.as_str().to_owned();
    let voice = config
        .voice
        .clone()
        .map(|section| (voice::songbird(), section));
    let inboxes = Arc::new(Inboxes {
        mcp: Arc::clone(&mcp),
        config: config.clone(),
        db: db.clone(),
        channels: Mutex::new(HashMap::new()),
    });
    let handler = Handler {
        db: db.clone(),
        discord,
        bot: OnceLock::new(),
        inboxes: Arc::clone(&inboxes),
        voice: voice.clone(),
        calls: Arc::new(Mutex::new(HashMap::new())),
    };
    let mut builder = Client::builder(&token, intents).event_handler(handler);
    if let Some((songbird, _)) = voice {
        builder = builder.register_songbird_with(songbird);
    }
    let mut client = builder.await.context("failed to build Discord client")?;
    if let Some((stackchan, channel)) = stackchan {
        stackchan.set_ask(ask_in(&inboxes, &client.http, channel));
    }
    if let Some(port) = config.webhook_port {
        let events = webhook::listen(port, db.clone()).await?;
        tokio::spawn(run_hooks(
            config.clone(),
            db.clone(),
            Arc::clone(&mcp),
            Arc::clone(&client.http),
            events,
        ));
    }
    tokio::spawn(run_scheduler(config, db, mcp, Arc::clone(&client.http)));
    client.start().await.context("Discord connection failed")
}

/// `ask_mokuzu` for a voice conversation: posts the request in `channel` and runs its prompt as a
/// turn there, returning what the turn said. Dropped early, the turn is stopped (`until_abandoned`).
fn ask_in(inboxes: &Arc<Inboxes>, http: &Arc<Http>, channel: ChannelId) -> voice::Ask {
    let (inboxes, http) = (Arc::clone(inboxes), Arc::clone(http));
    Arc::new(move |request: String, prompt: String| {
        let (inboxes, http) = (Arc::clone(&inboxes), Arc::clone(&http));
        Box::pin(async move {
            let posted = CreateMessage::new()
                .content(format!("🎙️ {request}"))
                .allowed_mentions(CreateAllowedMentions::new());
            let message = channel.send_message(&http, posted).await?.id;
            let (reply, said) = oneshot::channel();
            let input = Input::Text {
                content: prompt,
                attachments: Vec::new(),
                origin: channel,
                message,
                reply: Some(reply),
            };
            inboxes.deliver(&http, channel, input);
            said.await.context("mokuzu dropped the request")
        })
    })
}

/// Jobs (`job:<id>`) with a run in progress; one that comes due again while running is skipped.
static RUNNING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Marks `key` running until dropped; `None` if it already is.
struct Running(String);

impl Running {
    fn start(key: String) -> Option<Self> {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        running
            .get_or_insert_default()
            .insert(key.clone())
            .then(|| Self(key))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(running) = running.as_mut() {
            running.remove(&self.0);
        }
    }
}

/// Starts every due job, forever. A job missed while mokuzu was down runs once on startup.
async fn run_scheduler(config: Config, db: Db, mcp: Arc<Mcp>, http: Arc<Http>) {
    let mut tick = tokio::time::interval(CRON_TICK);
    // Conversations already kept open for their jobs since startup.
    let mut kept = HashSet::new();
    let mut last_tidy: Option<tokio::time::Instant> = None;
    loop {
        tick.tick().await;
        if let Err(err) = keep_job_threads(&db, &http, &mut kept).await {
            tracing::warn!("failed to keep job threads open: {err:#}");
        }
        if last_tidy.is_none_or(|at| at.elapsed() >= TIDY_EVERY) {
            last_tidy = Some(tokio::time::Instant::now());
            if let Err(err) = archive_idle_threads(&db, &http).await {
                tracing::warn!("failed to archive idle threads: {err:#}");
            }
        }
        if let Err(err) = start_due_jobs(&config, &db, &mcp, &http).await {
            tracing::warn!("scheduler tick failed: {err:#}");
        }
    }
}

/// Archives the threads mokuzu opened once idle past `THREAD_IDLE`, except those its jobs post
/// to. Discord's `auto_archive_duration` now only hides a thread in some clients and archives
/// after days or never, so threads pile up toward the server's 1000 active-thread cap.
/// Archiving also sets the hour back, for threads whose job was removed.
async fn archive_idle_threads(db: &Db, http: &Http) -> Result<()> {
    let jobs: HashSet<String> = db.jobs().await?.into_iter().map(|job| job.target).collect();
    let me = http.get_current_user().await?.id;
    let now = serenity::all::Timestamp::now().unix_timestamp();
    for guild in http.get_guilds(None, None).await? {
        for thread in guild.id.get_active_threads(http).await?.threads {
            let last = thread
                .last_message_id
                .map_or(thread.id.created_at(), |id| id.created_at());
            if thread.owner_id != Some(me)
                || jobs.contains(&format!("discord:{}", thread.id))
                || now - last.unix_timestamp() < THREAD_IDLE.as_secs() as i64
            {
                continue;
            }
            thread
                .id
                .edit_thread(
                    http,
                    EditThread::new()
                        .archived(true)
                        .auto_archive_duration(AutoArchiveDuration::OneHour),
                )
                .await?;
        }
    }
    Ok(())
}

/// Makes each thread a job posts to archive after a week idle instead of an hour, so it stays
/// in the channel list between runs. Each target is tried once per startup.
async fn keep_job_threads(db: &Db, http: &Http, kept: &mut HashSet<String>) -> Result<()> {
    for job in db.jobs().await? {
        if !kept.insert(job.target.clone()) {
            continue;
        }
        let Some(channel) = job
            .target
            .strip_prefix("discord:")
            .and_then(|id| id.parse().ok())
            .map(ChannelId::new)
        else {
            continue;
        };
        let Some(thread) = channel.to_channel(http).await?.guild() else {
            continue; // A DM.
        };
        if thread
            .thread_metadata
            .is_some_and(|m| m.auto_archive_duration != AutoArchiveDuration::OneWeek)
        {
            channel
                .edit_thread(
                    http,
                    EditThread::new()
                        .archived(false)
                        .auto_archive_duration(AutoArchiveDuration::OneWeek),
                )
                .await?;
        }
    }
    Ok(())
}

/// An `Io` posting to the Discord conversation `target` with nobody there to approve anything:
/// with the inbox's sender gone, `confirm` sees it closed and denies. Auto approval still
/// reviews and runs.
fn unattended_io(http: Arc<Http>, target: &str) -> Option<DiscordIo> {
    let Some(channel) = target
        .strip_prefix("discord:")
        .and_then(|id| id.parse().ok())
        .map(ChannelId::new)
    else {
        tracing::warn!(target, "not a Discord channel");
        return None;
    };
    let (_, inbox) = mpsc::unbounded_channel();
    Some(DiscordIo {
        http,
        web: reqwest::Client::new(),
        channel,
        inbox,
        approval: None,
        status: None,
        statuses: Vec::new(),
        board: None,
        said: None,
    })
}

/// Moves each due job to its next run (or deletes a one-off) before starting it, so a slow run
/// can't start twice. A job whose last run is still going skips this one.
// ponytail: scans every job each tick; query by next_run if job counts grow large.
async fn start_due_jobs(config: &Config, db: &Db, mcp: &Arc<Mcp>, http: &Arc<Http>) -> Result<()> {
    let now = chrono::Utc::now().with_timezone(&config.timezone);
    for job in db.jobs().await? {
        if job.next_run > now.timestamp() {
            break; // Sorted soonest first.
        }
        match job.schedule.as_deref().map(|s| cron::next_run(s, now)) {
            Some(Ok(next)) => db.set_next_run(job.id, next).await?,
            Some(Err(err)) => {
                tracing::warn!(job = job.id, "dropping job: {err}");
                db.remove_job(job.id).await?;
                continue;
            }
            None => {
                db.remove_job(job.id).await?;
            }
        }
        let Some(running) = Running::start(format!("job:{}", job.id)) else {
            tracing::info!(
                job = job.id,
                "skipping a run: the last one has not finished"
            );
            continue;
        };
        let (config, db, mcp, http) = (
            config.clone(),
            db.clone(),
            Arc::clone(mcp),
            Arc::clone(http),
        );
        tokio::spawn(async move {
            run_job(config, db, mcp, http, job).await;
            drop(running);
        });
    }
    Ok(())
}

/// Runs one job in its own fresh conversation and posts the result where the job was made.
#[tracing::instrument(skip_all, fields(job = job.id))]
async fn run_job(config: Config, db: Db, mcp: Arc<Mcp>, http: Arc<Http>, job: Job) {
    let Some(mut io) = unattended_io(http, &job.target) else {
        return;
    };
    // A run that replies `cron::SILENT` takes back its `⏰ job` status and leaves nothing.
    let mut quiet = Quiet::new(&mut io);
    let run = async {
        quiet
            .note(&format!("⏰ job #{} {}", job.id, job.name))
            .await?;
        let mut agent = Agent::new(config, db, mcp, &format!("cron:{}", job.id)).await?;
        // The last run's transcript stays on disk until the next one starts.
        agent.reset().await?;
        agent.posts_to(&job.target);
        agent
            .run_turn(&cron::prompt(&job), Vec::new(), &mut quiet)
            .await?;
        quiet.finish().await
    };
    match run.await {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(job = job.id, "job had nothing to say");
            io.delete_statuses().await;
        }
        Err(err) => {
            tracing::warn!("job failed: {err:#}");
            if let Err(err) = io
                .say(&format!(
                    "error: job #{} {} failed: {err:#}",
                    job.id, job.name
                ))
                .await
            {
                tracing::error!("failed to report job failure: {err:#}");
            }
        }
    }
}

/// Runs each webhook request as it comes; a webhook's requests run one after another.
async fn run_hooks(
    config: Config,
    db: Db,
    mcp: Arc<Mcp>,
    http: Arc<Http>,
    mut events: mpsc::UnboundedReceiver<(Hook, String)>,
) {
    // One run at a time per webhook, so its runs never share a conversation.
    // ponytail: one lock per webhook id ever woken, never freed; prune if webhooks churn a lot.
    let mut locks: HashMap<i64, Arc<tokio::sync::Mutex<()>>> = HashMap::new();
    while let Some((hook, body)) = events.recv().await {
        let lock = Arc::clone(locks.entry(hook.id).or_default());
        let (config, db, mcp, http) = (
            config.clone(),
            db.clone(),
            Arc::clone(&mcp),
            Arc::clone(&http),
        );
        tokio::spawn(async move {
            let _turn = lock.lock().await;
            run_hook(config, db, mcp, http, hook, body).await;
        });
    }
}

/// Runs one webhook request in the webhook's own fresh conversation and posts the result where
/// the webhook was made.
#[tracing::instrument(skip_all, fields(hook = hook.id))]
async fn run_hook(
    config: Config,
    db: Db,
    mcp: Arc<Mcp>,
    http: Arc<Http>,
    hook: Hook,
    body: String,
) {
    let Some(mut io) = unattended_io(http, &hook.target) else {
        return;
    };
    let run = async {
        io.note(&format!("🪝 webhook #{} {}", hook.id, hook.name))
            .await?;
        let mut agent = Agent::new(config, db, mcp, &format!("webhook:{}", hook.id)).await?;
        agent.reset().await?;
        agent.posts_to(&hook.target);
        agent.ask_for_every_action();
        agent
            .run_turn(&webhook::prompt(&hook, &body), Vec::new(), &mut io)
            .await
    };
    if let Err(err) = run.await {
        tracing::warn!("webhook run failed: {err:#}");
        if let Err(err) = io
            .say(&format!(
                "error: webhook #{} {} failed: {err:#}",
                hook.id, hook.name
            ))
            .await
        {
            tracing::error!("failed to report webhook failure: {err:#}");
        }
    }
}

struct Handler {
    db: Db,
    /// Who the bot acts on, in DMs and in each server.
    discord: DiscordSection,
    /// The bot's own user, known once connected.
    bot: OnceLock<UserId>,
    inboxes: Arc<Inboxes>,
    /// The voice manager and `[voice]`, when calls are on.
    voice: Option<(Arc<songbird::Songbird>, VoiceSection)>,
    /// Each server's call in progress, ended by notifying it.
    calls: Arc<Mutex<HashMap<GuildId, Arc<Notify>>>>,
}

/// The agent task of each channel's conversation, shared so a voice call can hand it requests.
struct Inboxes {
    /// MCP servers, shared by every channel's agent.
    mcp: Arc<Mcp>,
    config: Config,
    db: Db,
    /// Inbox of the task that owns each channel's conversation, and what stops its turn.
    channels: Mutex<HashMap<ChannelId, ChannelTask>>,
}

/// A channel's agent task: its inbox, and what stops its running turn.
type ChannelTask = (mpsc::UnboundedSender<Input>, Arc<Stop>);

impl Inboxes {
    /// Hands `input` to the channel's agent task, starting one for text if none is running.
    fn deliver(&self, http: &Arc<Http>, channel: ChannelId, input: Input) {
        let Ok(mut channels) = self.channels.lock() else {
            tracing::error!("channel map lock poisoned");
            return;
        };
        if !channels.contains_key(&channel) && matches!(input, Input::Decision { .. }) {
            return; // A click on an old approval; nothing is waiting for it.
        }
        let (inbox, _) = channels.entry(channel).or_insert_with(|| {
            let (tx, rx) = mpsc::unbounded_channel();
            let stop = Arc::new(Stop::default());
            tokio::spawn(run_channel(
                self.config.clone(),
                self.db.clone(),
                Arc::clone(&self.mcp),
                Arc::clone(http),
                channel,
                Arc::clone(&stop),
                rx,
            ));
            (tx, stop)
        });
        if inbox.send(input).is_err() {
            // The channel task died; drop it so the next message starts a fresh one.
            channels.remove(&channel);
        }
    }
}

impl Inboxes {
    /// Stops the turn running in `channel`; `false` if none is.
    fn stop(&self, channel: ChannelId) -> bool {
        lock(&self.channels)
            .get(&channel)
            .is_some_and(|(_, stop)| stop.stop())
    }
}

impl Handler {
    fn deliver(&self, http: &Arc<Http>, channel: ChannelId, input: Input) {
        self.inboxes.deliver(http, channel, input);
    }

    /// `/voice` joins the sender's voice channel for a call; `/hangup` ends the call. Requests
    /// the call hands to mokuzu run in `msg`'s channel.
    async fn voice_command(&self, ctx: &Context, msg: &Message, author: u64, content: &str) {
        let reply = match self.start_or_end_call(ctx, msg, author, content).await {
            Ok(reply) => reply,
            Err(err) => format!("error: {err:#}"),
        };
        if let Err(err) = msg.channel_id.say(&ctx.http, reply).await {
            tracing::warn!("failed to answer a voice command: {err:#}");
        }
    }

    async fn start_or_end_call(
        &self,
        ctx: &Context,
        msg: &Message,
        author: u64,
        content: &str,
    ) -> Result<String> {
        if self.voice.is_none() {
            return Ok("Voice calls need a [voice] section in the config.".to_owned());
        }
        let Some(guild) = msg.guild_id else {
            return Ok("Voice calls work in a server, not in DMs.".to_owned());
        };
        if content == voice::HANGUP_COMMAND {
            let stop = lock(&self.calls).remove(&guild);
            return Ok(match stop {
                Some(stop) => {
                    stop.notify_one();
                    "📴 Hanging up.".to_owned()
                }
                None => "No call in this server.".to_owned(),
            });
        }
        let state = guild
            .get_user_voice_state(&ctx.http, UserId::new(author))
            .await;
        let Some(channel) = state.ok().and_then(|state| state.channel_id) else {
            return Ok(format!(
                "Join a voice channel first, then send {}.",
                voice::VOICE_COMMAND
            ));
        };
        self.start_call(&ctx.http, guild, channel, author, msg.channel_id)
    }

    /// Joins `channel` for a call with `author`, unless the server has one going. The agent
    /// answers in `text_channel`.
    fn start_call(
        &self,
        http: &Arc<Http>,
        guild: GuildId,
        channel: ChannelId,
        author: u64,
        text_channel: ChannelId,
    ) -> Result<String> {
        let Some((songbird, section)) = &self.voice else {
            return Ok("Voice calls need a [voice] section in the config.".to_owned());
        };
        let stop = Arc::new(Notify::new());
        {
            let mut calls = lock(&self.calls);
            if calls.contains_key(&guild) {
                return Ok(format!(
                    "Already in a call here; send {} to end it.",
                    voice::HANGUP_COMMAND
                ));
            }
            calls.insert(guild, Arc::clone(&stop));
        }
        let ask = self.ask(http, text_channel);
        let (songbird, section, http, calls, db) = (
            Arc::clone(songbird),
            section.clone(),
            Arc::clone(http),
            Arc::clone(&self.calls),
            self.db.clone(),
        );
        tokio::spawn(async move {
            // Loaded once per call, so the realtime model knows who it is talking to.
            let memory = match db.memories().await {
                Ok(entries) => entries.into_iter().map(|entry| entry.content).collect(),
                Err(err) => {
                    tracing::warn!("voice call goes without memory: {err:#}");
                    Vec::new()
                }
            };
            let caller = voice::Caller { id: author, memory };
            let ended = voice::call(
                songbird,
                section,
                guild,
                channel,
                caller,
                ask,
                Arc::clone(&stop),
            )
            .await;
            {
                let mut calls = lock(&calls);
                if calls.get(&guild).is_some_and(|s| Arc::ptr_eq(s, &stop)) {
                    calls.remove(&guild);
                }
            }
            let note = match ended {
                Ok(()) => "📴 Call ended.".to_owned(),
                Err(err) => {
                    tracing::warn!("voice call failed: {err:#}");
                    format!("📴 Call ended: {err:#}")
                }
            };
            if let Err(err) = text_channel.say(&http, note).await {
                tracing::warn!("failed to report the end of a call: {err:#}");
            }
        });
        Ok(format!(
            "📞 Joining <#{channel}>. Talk to me there; {} ends the call.",
            voice::HANGUP_COMMAND
        ))
    }

    /// `ask_mokuzu` for a call: see `ask_in`.
    fn ask(&self, http: &Arc<Http>, channel: ChannelId) -> voice::Ask {
        ask_in(&self.inboxes, http, channel)
    }

    /// `/stop` typed as text: stops the turn running in `msg`'s conversation.
    async fn stop(&self, ctx: &Context, msg: &Message) {
        let reaction = if self.inboxes.stop(msg.channel_id) {
            DONE
        } else {
            NOTHING_TO_STOP
        };
        if let Err(err) = msg.react(&ctx.http, reaction).await {
            tracing::warn!("failed to react to message: {err:#}");
        }
    }

    /// `/restart` typed as text: restarts the background service, answering with the outcome.
    async fn restart(&self, ctx: &Context, msg: &Message) {
        let Some(text) = restart_refusal() else {
            if let Err(err) = msg.reply(&ctx.http, RESTARTING).await {
                tracing::warn!("failed to answer /restart: {err:#}");
            }
            return restart(&ctx.http, msg.channel_id).await;
        };
        if let Err(err) = msg.reply(&ctx.http, text).await {
            tracing::warn!("failed to answer /restart: {err:#}");
        }
    }

    /// Starts a turn for `content`: acknowledges `msg`, opens a thread on it in a server text
    /// channel, and hands the prompt to that conversation.
    async fn accept(
        &self,
        ctx: &Context,
        msg: &Message,
        content: String,
        attachments: Vec<Attachment>,
        author: u64,
    ) {
        if [voice::VOICE_COMMAND, voice::HANGUP_COMMAND].contains(&content.trim()) {
            self.voice_command(ctx, msg, author, content.trim()).await;
            return;
        }
        // Acknowledge right away so the user knows the bot has it before the model answers.
        if let Err(err) = msg.react(&ctx.http, RECEIVED).await {
            tracing::warn!("failed to react to message: {err:#}");
        }
        let channel = match route(ctx, msg, &content, &self.inboxes.config).await {
            Ok(channel) => channel,
            Err(err) => {
                tracing::warn!("failed to open a thread, answering in place: {err:#}");
                msg.channel_id
            }
        };
        let input = Input::Text {
            content,
            attachments,
            origin: msg.channel_id,
            message: msg.id,
            reply: None,
        };
        self.deliver(&ctx.http, channel, input);
    }

    /// A slash command picked from Discord's list: the bot answers it with the command as text,
    /// then treats that reply like the user's own message.
    async fn on_command(&self, ctx: &Context, command: &CommandInteraction) -> Result<()> {
        let author = command.user.id.get();
        if !self.discord.allows(author) {
            let reply = CreateInteractionResponseMessage::new()
                .content("You are not allowed to talk to this bot.")
                .ephemeral(true);
            return Ok(command
                .create_response(&ctx.http, CreateInteractionResponse::Message(reply))
                .await?);
        }
        if command.data.name == STOP_COMMAND[1..] {
            let text = if self.inboxes.stop(command.channel_id) {
                "⏹️ stopping"
            } else {
                "Nothing is running here."
            };
            let reply = CreateInteractionResponseMessage::new()
                .content(text)
                .ephemeral(true);
            return Ok(command
                .create_response(&ctx.http, CreateInteractionResponse::Message(reply))
                .await?);
        }
        if command.data.name == RESTART_COMMAND[1..] {
            let refusal = restart_refusal();
            let reply =
                CreateInteractionResponseMessage::new().content(refusal.unwrap_or(RESTARTING));
            command
                .create_response(&ctx.http, CreateInteractionResponse::Message(reply))
                .await?;
            if refusal.is_none() {
                restart(&ctx.http, command.channel_id).await;
            }
            return Ok(());
        }
        let mut content = format!("/{}", command.data.name);
        for option in &command.data.options {
            if let Some(text) = option.value.as_str() {
                content.push(' ');
                content.push_str(text);
            }
        }
        let reply = CreateInteractionResponseMessage::new()
            .content(&content)
            .allowed_mentions(CreateAllowedMentions::new());
        command
            .create_response(&ctx.http, CreateInteractionResponse::Message(reply))
            .await?;
        let msg = command.get_response(&ctx.http).await?;
        self.accept(ctx, &msg, content, Vec::new(), author).await;
        Ok(())
    }

    async fn on_click(&self, ctx: &Context, click: &ComponentInteraction) -> Result<()> {
        let run = match click.data.custom_id.as_str() {
            RUN => true,
            DENY => false,
            _ => return Ok(()),
        };
        if !self.discord.allows(click.user.id.get()) {
            let reply = CreateInteractionResponseMessage::new()
                .content("You are not allowed to approve changes.")
                .ephemeral(true);
            return Ok(click
                .create_response(&ctx.http, CreateInteractionResponse::Message(reply))
                .await?);
        }
        // Answer within Discord's 3-second window: drop the buttons and show the decision.
        let status = if run {
            "▶️ running…"
        } else {
            "✖️ denied"
        };
        let update = CreateInteractionResponseMessage::new()
            .content(format!("{}\n{status}", click.message.content))
            .components(Vec::new());
        click
            .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(update))
            .await?;
        self.deliver(
            &ctx.http,
            click.channel_id,
            Input::Decision {
                message: click.message.id,
                run,
            },
        );
        Ok(())
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn message(&self, ctx: Context, msg: Message) {
        let author = msg.author.id.get();
        if msg.author.bot || !self.discord.allows(author) {
            return;
        }
        let Some(&bot) = self.bot.get() else {
            return;
        };
        let content = strip_mention(&msg.content, bot);
        if content == STOP_COMMAND {
            self.stop(&ctx, &msg).await;
            return;
        }
        if content == RESTART_COMMAND {
            self.restart(&ctx, &msg).await;
            return;
        }
        let attachments = msg
            .attachments
            .iter()
            .filter(|a| {
                image_type(a).is_some()
                    || is_text(a)
                    || is_document(a)
                    || (self.voice.is_some() && is_audio(a))
            })
            .cloned()
            .collect();
        self.accept(&ctx, &msg, content, attachments, author).await;
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        let _ = self.bot.set(ready.user.id);
        // Listed so Discord suggests them when the user types `/`; typing them as text still works.
        let mut commands = vec![
            CreateCommand::new("cast")
                .description("Send out a cast of crabs: many agents researching at once")
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "request",
                        "What to research",
                    )
                    .required(true),
                ),
            CreateCommand::new("browser")
                .description("Get a link to a live view of mokuzu's browser"),
            CreateCommand::new(&STOP_COMMAND[1..])
                .description("Stop what mokuzu is doing in this conversation"),
            CreateCommand::new(&RESTART_COMMAND[1..])
                .description("Restart mokuzu's background service"),
        ];
        if self.voice.is_some() {
            commands.push(
                CreateCommand::new("voice")
                    .description("Talk with mokuzu in the voice channel you are in"),
            );
            commands.push(CreateCommand::new("hangup").description("End the voice call"));
        }
        if let Err(err) = Command::set_global_commands(&ctx.http, commands).await {
            tracing::warn!("failed to register slash commands: {err:#}");
        }
        // Printed, not logged, so `mokuzu serve` shows it at the default log level.
        eprintln!("connected to Discord as {}", ready.user.name);
    }

    /// Someone allowed to talk to the bot joining one of `[voice] channels` starts a call there,
    /// answered in the channel's own text chat.
    async fn voice_state_update(&self, ctx: Context, old: Option<VoiceState>, new: VoiceState) {
        let (Some((_, section)), Some(guild), Some(channel)) =
            (&self.voice, new.guild_id, new.channel_id)
        else {
            return;
        };
        let author = new.user_id.get();
        let moved_in = old.and_then(|old| old.channel_id) != Some(channel);
        if !moved_in
            || !section.channels.contains(&channel.get())
            || self.bot.get() == Some(&new.user_id)
            || !self.discord.allows(author)
            || lock(&self.calls).contains_key(&guild)
        {
            return;
        }
        if let Err(err) = self.start_call(&ctx.http, guild, channel, author, channel) {
            tracing::warn!("failed to start a voice call: {err:#}");
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let result = match interaction {
            Interaction::Component(click) => self.on_click(&ctx, &click).await,
            Interaction::Command(command) => self.on_command(&ctx, &command).await,
            _ => Ok(()),
        };
        if let Err(err) = result {
            tracing::warn!("failed to handle interaction: {err:#}");
        }
    }
}

const RESTARTING: &str = "🔄 restarting";

/// Why `/restart` can't run here, if it can't.
fn restart_refusal() -> Option<&'static str> {
    (!crate::service::installed())
        .then_some("No background service is installed; run `mokuzu install` first.")
}

/// Starts `mokuzu restart`, called once "restarting" is sent since the restart can land before
/// anything sent after it; turns running in any conversation are cut off. Failures go to `channel`.
async fn restart(http: &Http, channel: ChannelId) {
    if let Err(err) = crate::service::spawn_restart() {
        tracing::error!("{err:#}");
        let _ = channel.say(http, format!("error: {err:#}")).await;
    }
}

/// Where `msg` is answered: a new thread off a message in a server text channel (when
/// `discord.threads` is on), otherwise the channel itself. A new thread starts with the message's first line as its name, and the
/// model renames it in the background.
async fn route(ctx: &Context, msg: &Message, content: &str, config: &Config) -> Result<ChannelId> {
    let here = msg.channel_id;
    if msg.guild_id.is_none() || config.discord.as_ref().is_some_and(|d| !d.threads) {
        return Ok(here);
    }
    // ponytail: one channel lookup per server message; enable serenity's cache if volume grows.
    let Some(channel) = here.to_channel(&ctx.http).await?.guild() else {
        return Ok(here);
    };
    Ok(match channel.kind {
        ChannelType::Text | ChannelType::News => {
            let thread = CreateThread::new(thread_name(content))
                .auto_archive_duration(AutoArchiveDuration::OneHour);
            let thread = here
                .create_thread_from_message(&ctx.http, msg.id, thread)
                .await?;
            let (http, config, content) = (ctx.http.clone(), config.clone(), content.to_owned());
            tokio::spawn(async move { rename(&http, thread.id, &config, &content).await });
            thread.id
        }
        _ => here,
    })
}

/// Renames `thread` to a title the model writes for `content`; failures are only logged, and
/// the thread keeps its first-line name.
async fn rename(http: &Http, thread: ChannelId, config: &Config, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let title = match agent::title(config, content).await {
        Ok(title) if !title.is_empty() => thread_name(&title),
        Ok(_) => return,
        Err(err) => {
            tracing::warn!("failed to title thread: {err:#}");
            return;
        }
    };
    if let Err(err) = thread
        .edit_thread(http, EditThread::new().name(title))
        .await
    {
        tracing::warn!("failed to rename thread: {err:#}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// `content` without @mentions of `bot`, which only say who the message is for.
fn strip_mention(content: &str, bot: UserId) -> String {
    content
        .replace(&format!("<@{bot}>"), "")
        .replace(&format!("<@!{bot}>"), "")
        .trim()
        .to_owned()
}

/// The message's first line, shortened to fit a thread name.
fn thread_name(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut name: String = line.chars().take(MAX_THREAD_NAME_CHARS).collect();
    if name.len() < line.len() {
        name.push('…');
    }
    if name.is_empty() {
        name.push_str("mokuzu");
    }
    name
}

#[tracing::instrument(skip_all, fields(channel = %channel))]
async fn run_channel(
    config: Config,
    db: Db,
    mcp: Arc<Mcp>,
    http: Arc<Http>,
    channel: ChannelId,
    stop: Arc<Stop>,
    inbox: mpsc::UnboundedReceiver<Input>,
) {
    let key = format!("discord:{channel}");
    let voice = config.voice.clone();
    let mut agent = match Agent::new(config, db, mcp, &key).await {
        Ok(agent) => agent,
        Err(err) => {
            tracing::error!("failed to start agent: {err:#}");
            return;
        }
    };
    agent.stop_with(Arc::clone(&stop));
    let mut io = DiscordIo {
        http,
        web: reqwest::Client::new(),
        channel,
        inbox,
        approval: None,
        status: None,
        statuses: Vec::new(),
        board: None,
        said: None,
    };
    // Input that ended a merged burst, handled next on its own.
    let mut next = None;
    loop {
        let input = match next.take() {
            Some(input) => input,
            None => match io.inbox.recv().await {
                Some(input) => input,
                None => break,
            },
        };
        let (mut content, mut attachments, origin, message, mut reply) = match input {
            Input::Text {
                content,
                attachments,
                origin,
                message,
                reply,
            } => (content, attachments, origin, message, reply),
            Input::Decision { .. } => continue, // A click on an approval that already timed out.
        };
        let mut messages = vec![(origin, message)];
        // A call's request is answered on its own, so its reply holds only its answer.
        if reply.is_none() {
            next =
                merge_waiting(&mut io.inbox, &mut content, &mut attachments, &mut messages).await;
        } else if reply.as_ref().is_some_and(oneshot::Sender::is_closed) {
            // The call ended or gave up on this request while it waited for its turn.
            io.finish_all(&messages, false).await;
            continue;
        }
        io.said = reply.is_some().then(String::new);
        let prompt = content.trim();
        if prompt.is_empty() && attachments.is_empty() {
            io.finish_all(&messages, true).await;
            continue;
        }
        io.status = None;
        io.statuses.clear();
        let typing = io.channel.start_typing(&io.http);
        let turn = async {
            match download(&io.web, &attachments, voice.as_ref()).await {
                Ok((text, images)) => {
                    let prompt = format!("{prompt}{text}");
                    agent.run_turn(prompt.trim(), images, &mut io).await
                }
                Err(err) => Err(err),
            }
        };
        let result = match reply.as_mut() {
            Some(reply) => until_abandoned(turn, reply, &stop).await,
            None => turn.await,
        };
        drop(typing);
        if let Err(err) = &result {
            tracing::warn!("turn failed: {err:#}");
            let text = if err.is::<Stopped>() {
                "⏹️ stopped".to_owned()
            } else {
                format!("error: {err:#}")
            };
            if let Err(err) = io.say(&text).await {
                tracing::error!("failed to report error: {err:#}");
            }
        }
        if let (Some(reply), Some(said)) = (reply, io.said.take()) {
            let said = if said.trim().is_empty() {
                "(mokuzu did the request and had nothing to add)".to_owned()
            } else {
                said
            };
            let _ = reply.send(said);
        }
        io.finish_all(&messages, result.is_ok()).await;
    }
}

/// Runs a voice call's `turn`, stopping it once the call stops waiting for `reply` (hung up, or
/// `ASK_LIMIT` passed), so it doesn't go on working, or waiting for approval, unheard.
async fn until_abandoned(
    turn: impl Future<Output = Result<()>>,
    reply: &mut oneshot::Sender<String>,
    stop: &Stop,
) -> Result<()> {
    tokio::pin!(turn);
    tokio::select! {
        result = &mut turn => return result,
        () = reply.closed() => {}
    }
    // `stop` only reaches a turn past its setup (e.g. compaction), so retry until it does.
    loop {
        if stop.stop() {
            return turn.await;
        }
        tokio::select! {
            result = &mut turn => return result,
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

/// Folds text messages into one prompt until `inbox` stays quiet for `MERGE_QUIET` or `MERGE_CAP`
/// passes, so a burst,
/// or messages sent while a turn ran, is answered once. Stops at a voice call's request, which is
/// returned to handle after this prompt.
async fn merge_waiting(
    inbox: &mut mpsc::UnboundedReceiver<Input>,
    content: &mut String,
    attachments: &mut Vec<Attachment>,
    messages: &mut Vec<(ChannelId, MessageId)>,
) -> Option<Input> {
    let cap = tokio::time::Instant::now() + MERGE_CAP;
    loop {
        let quiet = tokio::time::Instant::now() + MERGE_QUIET;
        let Ok(Some(input)) = tokio::time::timeout_at(quiet.min(cap), inbox.recv()).await else {
            return None;
        };
        let Input::Text {
            content: more,
            attachments: more_attachments,
            origin,
            message,
            reply,
        } = input
        else {
            continue;
        };
        // A call's request goes alone, so its reply holds only its answer.
        if reply.is_some() {
            return Some(Input::Text {
                content: more,
                attachments: more_attachments,
                origin,
                message,
                reply,
            });
        }
        content.push('\n');
        content.push_str(&more);
        attachments.extend(more_attachments);
        messages.push((origin, message));
    }
}

struct DiscordIo {
    http: Arc<Http>,
    /// Downloads image attachments.
    web: reqwest::Client,
    channel: ChannelId,
    inbox: mpsc::UnboundedReceiver<Input>,
    /// The last approved command's message and its command block, where the output goes.
    approval: Option<(MessageId, String)>,
    /// The status message notes are being collected into, and its text so far.
    status: Option<(MessageId, String)>,
    /// Status and board messages sent this turn, so a silent job run can take them back.
    statuses: Vec<MessageId>,
    /// The live board message, edited in place until the board is let go.
    board: Option<MessageId>,
    /// What the turn has said so far, when it answers a voice call's request.
    said: Option<String>,
}

impl DiscordIo {
    /// Sends a message that can't ping anyone, whatever the model or a search result put in it.
    async fn send(&self, message: CreateMessage) -> Result<MessageId> {
        let message = message.allowed_mentions(CreateAllowedMentions::new());
        Ok(self
            .channel
            .send_message(&self.http, message)
            .await
            .context("failed to send Discord message")?
            .id)
    }

    /// Swaps the bot's 👀 on `message` in `origin` for ✅ or ❌; failures are only logged.
    async fn finish(&self, origin: ChannelId, message: MessageId, ok: bool) {
        let swap = async {
            origin
                .delete_reaction(&self.http, message, None, RECEIVED)
                .await?;
            let done = if ok { DONE } else { FAILED };
            origin.create_reaction(&self.http, message, done).await
        };
        if let Err(err) = swap.await {
            tracing::warn!("failed to update reaction: {err:#}");
        }
    }

    async fn finish_all(&self, messages: &[(ChannelId, MessageId)], ok: bool) {
        for &(origin, message) in messages {
            self.finish(origin, message, ok).await;
        }
    }

    /// Replaces the approval message's text and removes its buttons; failures are only logged.
    async fn settle(&self, message: MessageId, content: String) {
        let edit = EditMessage::new().content(content).components(Vec::new());
        if let Err(err) = self.channel.edit_message(&self.http, message, edit).await {
            tracing::warn!("failed to update approval message: {err:#}");
        }
    }

    /// Deletes the status and board messages sent this turn; failures are only logged.
    async fn delete_statuses(&mut self) {
        for message in self.statuses.drain(..) {
            if let Err(err) = self.channel.delete_message(&self.http, message).await {
                tracing::warn!("failed to delete status message: {err:#}");
            }
        }
    }
}

impl Io for DiscordIo {
    async fn say(&mut self, text: &str) -> Result<()> {
        if let Some(said) = &mut self.said {
            said.push_str(text);
            said.push('\n');
        }
        // Notes after this reply start a new status message below it.
        self.status = None;
        for chunk in chunks(text, MAX_MESSAGE_CHARS) {
            self.send(CreateMessage::new().content(chunk)).await?;
        }
        Ok(())
    }

    /// Shows `text` as small gray subtext, merging back-to-back notes into one edited message.
    async fn note(&mut self, text: &str) -> Result<()> {
        let first_line = text.lines().next().unwrap_or_default();
        let line: String = format!("-# {first_line}")
            .chars()
            .take(MAX_STATUS_CHARS)
            .collect();
        if let Some((message, body)) = &mut self.status
            && body.chars().count() + line.chars().count() < MAX_MESSAGE_CHARS
        {
            body.push('\n');
            body.push_str(&line);
            let edit = EditMessage::new().content(body.as_str());
            if let Err(err) = self.channel.edit_message(&self.http, *message, edit).await {
                tracing::warn!("failed to update status message: {err:#}");
            }
            return Ok(());
        }
        let message = self.send(CreateMessage::new().content(&line)).await?;
        self.statuses.push(message);
        self.status = Some((message, line));
        Ok(())
    }

    async fn board(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            self.board = None;
            return Ok(());
        }
        let body: String = text.chars().take(MAX_MESSAGE_CHARS).collect();
        if let Some(message) = self.board {
            let edit = EditMessage::new().content(body.as_str());
            if let Err(err) = self.channel.edit_message(&self.http, message, edit).await {
                tracing::warn!("failed to update board message: {err:#}");
            }
            return Ok(());
        }
        // Notes after the board start a new status message below it.
        self.status = None;
        let message = self.send(CreateMessage::new().content(body)).await?;
        self.statuses.push(message);
        self.board = Some(message);
        Ok(())
    }

    async fn send_file(&mut self, name: &str, bytes: Vec<u8>) -> Result<()> {
        self.status = None;
        self.send(CreateMessage::new().add_file(CreateAttachment::bytes(bytes, name)))
            .await?;
        Ok(())
    }

    async fn confirm(&mut self, command: &str) -> Result<bool> {
        let block = code_block("", command, MAX_MESSAGE_CHARS / 2);
        let buttons = CreateActionRow::Buttons(vec![
            CreateButton::new(RUN)
                .label("Run")
                .style(ButtonStyle::Success),
            CreateButton::new(DENY)
                .label("Deny")
                .style(ButtonStyle::Danger),
        ]);
        self.status = None;
        let message = self
            .send(
                CreateMessage::new()
                    .content(&block)
                    .components(vec![buttons]),
            )
            .await
            .context("failed to send approval request")?;
        let deadline = tokio::time::Instant::now() + CONFIRM_TIMEOUT;
        let run = loop {
            match tokio::time::timeout_at(deadline, self.inbox.recv()).await {
                Err(_) => {
                    self.settle(message, format!("{block}\n⌛ timed out, not run"))
                        .await;
                    return Ok(false);
                }
                Ok(None) => return Ok(false),
                // The click handler already updated the message.
                Ok(Some(Input::Decision { message: id, run })) if id == message => break run,
                Ok(Some(Input::Decision { .. })) => {}
                // Typing an answer still works; anything but `y` is a no.
                Ok(Some(Input::Text {
                    content,
                    origin,
                    message: reply,
                    ..
                })) => {
                    let run = content.trim().eq_ignore_ascii_case("y");
                    self.finish(origin, reply, true).await;
                    let status = if run {
                        "▶️ running…"
                    } else {
                        "✖️ denied"
                    };
                    self.settle(message, format!("{block}\n{status}")).await;
                    break run;
                }
            }
        };
        if run {
            self.approval = Some((message, block));
        }
        Ok(run)
    }

    async fn ran(&mut self, output: &str, ok: bool) -> Result<()> {
        let Some((message, block)) = self.approval.take() else {
            return Ok(());
        };
        let status = if ok { "✅ done" } else { "❌ failed" };
        let mut content = format!("{block}\n{status}");
        let room = MAX_MESSAGE_CHARS.saturating_sub(content.chars().count() + 16);
        let output = output.trim();
        if !output.is_empty() && room > 100 {
            content.push('\n');
            content.push_str(&code_block("", &tail(output, room), room));
        }
        self.settle(message, content).await;
        Ok(())
    }
}

/// The attachment's image format, if it is an image the model can read.
fn image_type(attachment: &Attachment) -> Option<ImageMediaType> {
    let mime = attachment
        .content_type
        .as_deref()?
        .split(';')
        .next()?
        .trim();
    ImageMediaType::from_mime_type(mime)
}

/// Whether the attachment is text to read into the prompt.
fn is_text(attachment: &Attachment) -> bool {
    attachment
        .content_type
        .as_deref()
        .is_some_and(|mime| mime.starts_with("text/") || mime.starts_with("application/json"))
}

/// Whether the attachment is audio, like a Discord voice message, to transcribe into the prompt.
fn is_audio(attachment: &Attachment) -> bool {
    attachment
        .content_type
        .as_deref()
        .is_some_and(|mime| mime.starts_with("audio/"))
}

/// Whether the attachment is a PDF or Office document to read into the prompt as text.
fn is_document(attachment: &Attachment) -> bool {
    document::has_document_name(&attachment.filename)
}

/// Downloads `attachments` for the model: text files as prompt text to append, images as images.
/// Documents become their text, cut to `MAX_DOCUMENT_CHARS`, and a PDF's first pages also come as
/// images. Audio becomes its transcript with `voice`'s key, and is left out without one. Files
/// over `MAX_TEXT_BYTES`, `MAX_IMAGE_BYTES`, `document::MAX_BYTES`, or
/// `voice::MAX_TRANSCRIBE_BYTES` are left out.
async fn download(
    web: &reqwest::Client,
    attachments: &[Attachment],
    voice: Option<&VoiceSection>,
) -> Result<(String, Vec<Image>)> {
    let mut text = String::new();
    let mut images = Vec::new();
    for attachment in attachments {
        let media_type = image_type(attachment);
        let audio = is_audio(attachment).then_some(voice).flatten();
        if is_audio(attachment) && audio.is_none() {
            continue;
        }
        let limit = if media_type.is_some() {
            MAX_IMAGE_BYTES
        } else if audio.is_some() {
            voice::MAX_TRANSCRIBE_BYTES
        } else if is_document(attachment) {
            u32::try_from(document::MAX_BYTES).unwrap_or(u32::MAX)
        } else {
            MAX_TEXT_BYTES
        };
        if attachment.size > limit {
            tracing::warn!(
                "skipping {}: {} bytes",
                attachment.filename,
                attachment.size
            );
            continue;
        }
        let bytes = web
            .get(&attachment.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("failed to download {}", attachment.filename))?
            .bytes()
            .await
            .with_context(|| format!("failed to download {}", attachment.filename))?;
        if media_type.is_some() {
            images.push(document::image(&bytes, media_type));
        } else if let Some(section) = audio {
            let body =
                match voice::transcribe(web, section, &attachment.filename, bytes.to_vec()).await {
                    Ok(transcript) => transcript,
                    Err(err) => format!("(could not transcribe this audio: {err:#})"),
                };
            text.push_str(&format!(
                "\n\n[voice message {}, transcribed]\n{body}",
                attachment.filename
            ));
        } else if is_document(attachment) {
            let body = match document::extract(bytes.to_vec()).await {
                Ok(body) => clip(&body, MAX_DOCUMENT_CHARS),
                Err(err) => format!("(could not read this document: {err:#})"),
            };
            text.push_str(&format!("\n\n[{}]\n{body}", attachment.filename));
            if bytes.starts_with(b"%PDF-")
                && let Some((note, pages)) =
                    document::preview(bytes.to_vec(), &attachment.url).await
            {
                text.push_str(&format!("\n{note}"));
                images.extend(pages);
            }
        } else {
            text.push_str(&format!(
                "\n\n[{}]\n{}",
                attachment.filename,
                String::from_utf8_lossy(&bytes)
            ));
        }
    }
    Ok((text, images))
}

/// `text` cut to `max` characters, saying how much was left out.
fn clip(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}\n[cut: {max} of {total} characters shown]")
}

/// Wraps `text` in a code fence, cut to `max` characters, so it can't break out of the fence.
fn code_block(lang: &str, text: &str, max: usize) -> String {
    let text = text.replace("```", "`\u{200b}``");
    let cut: String = text.chars().take(max).collect();
    let more = if cut.len() < text.len() { "\n…" } else { "" };
    format!("```{lang}\n{cut}{more}\n```")
}

/// The last `max` characters of `text`, marked when cut, since errors usually come last.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().skip(count - max + 2).collect();
    format!("…\n{kept}")
}

/// Splits `text` into pieces of at most `max` characters.
fn chunks(text: &str, max: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(max)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_job_cannot_start_again_until_it_ends() {
        let first = Running::start("test:7".to_owned()).expect("first run");
        assert!(Running::start("test:7".to_owned()).is_none());
        assert!(Running::start("test:8".to_owned()).is_some());
        drop(first);
        assert!(Running::start("test:7".to_owned()).is_some());
    }

    #[test]
    fn chunks_respect_limit_and_keep_all_text() {
        let text = "é".repeat(2 * MAX_MESSAGE_CHARS + 3);
        let parts = chunks(&text, MAX_MESSAGE_CHARS);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_MESSAGE_CHARS));
        assert_eq!(parts.concat(), text);
        assert!(chunks("", MAX_MESSAGE_CHARS).is_empty());
    }

    #[tokio::test]
    async fn merge_waiting_joins_burst_and_stops_at_new() {
        let text = |content: &str, id: u64| Input::Text {
            content: content.to_owned(),
            attachments: Vec::new(),
            origin: ChannelId::new(1),
            message: MessageId::new(id),
            reply: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        for input in [
            text("b", 2),
            Input::Decision {
                message: MessageId::new(9),
                run: true,
            },
            text("c", 3),
        ] {
            tx.send(input).unwrap();
        }
        drop(tx);
        let mut content = "a".to_owned();
        let mut attachments = Vec::new();
        let mut messages = vec![(ChannelId::new(1), MessageId::new(1))];
        let next = merge_waiting(&mut rx, &mut content, &mut attachments, &mut messages).await;
        assert_eq!(content, "a\nb\nc");
        assert_eq!(messages.len(), 3);
        assert!(next.is_none());
    }

    #[tokio::test]
    async fn merge_waiting_stops_at_a_call_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for (id, call) in [(2, false), (3, true)] {
            let input = Input::Text {
                content: "more".to_owned(),
                attachments: Vec::new(),
                origin: ChannelId::new(1),
                message: MessageId::new(id),
                reply: call.then(|| oneshot::channel().0),
            };
            tx.send(input).unwrap();
        }
        drop(tx);
        let mut content = "a".to_owned();
        let mut messages = Vec::new();
        let next = merge_waiting(&mut rx, &mut content, &mut Vec::new(), &mut messages).await;
        assert_eq!(content, "a\nmore");
        assert!(matches!(next, Some(Input::Text { reply: Some(_), .. })));
    }

    #[tokio::test]
    async fn merge_waiting_stops_at_cap() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for id in 2.. {
                let input = Input::Text {
                    content: "more".to_owned(),
                    attachments: Vec::new(),
                    origin: ChannelId::new(1),
                    message: MessageId::new(id),
                    reply: None,
                };
                if tx.send(input).is_err() {
                    break;
                }
                tokio::time::sleep(MERGE_QUIET / 2).await;
            }
        });
        let start = tokio::time::Instant::now();
        let mut content = String::new();
        let mut messages = Vec::new();
        merge_waiting(&mut rx, &mut content, &mut Vec::new(), &mut messages).await;
        assert!(start.elapsed() < MERGE_CAP + MERGE_QUIET / 2);
        assert!(messages.len() >= 2);
    }

    #[test]
    fn strip_mention_drops_only_the_bot() {
        let bot = UserId::new(42);
        assert_eq!(strip_mention("<@42> hi <@7>", bot), "hi <@7>");
        assert_eq!(strip_mention("hi <@!42>", bot), "hi");
    }

    #[test]
    fn thread_name_uses_first_line_within_limit() {
        assert_eq!(thread_name("\n  check disk  \nmore"), "check disk");
        assert_eq!(thread_name("   "), "mokuzu");
        let long = thread_name(&"磁".repeat(200));
        assert_eq!(long.chars().count(), MAX_THREAD_NAME_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn code_block_and_tail_stay_within_limits() {
        assert_eq!(code_block("sh", "ls", 10), "```sh\nls\n```");
        let fenced = code_block("", "a```b", 100);
        assert_eq!(fenced.matches("```").count(), 2, "{fenced}");
        assert!(code_block("", &"x".repeat(50), 10).contains("xxxxxxxxxx\n…"));
        assert_eq!(tail("short", 10), "short");
        let cut = tail(&"é".repeat(50), 10);
        assert!(cut.starts_with("…\n") && cut.chars().count() == 10, "{cut}");
    }
}
