//! Stack-chan: an M5Stack desk robot (StackChan firmware, built on xiaozhi-esp32) that talks with
//! mokuzu by voice the way a Discord call does: `voice::talk` holds the conversation and hands
//! anything past small talk to the agent with `ask_mokuzu`, run in `[stackchan] channel`.
//!
//! The robot boots by posting to `/ota`, which points it at `/ws`. There it streams its microphone
//! as 60 ms Opus frames at 16 kHz and plays the 24 kHz Opus frames sent back between `tts start`
//! and `tts stop`. The same socket carries MCP: the robot serves its tools (head, lights, camera,
//! reminders), which mokuzu's agent reaches through the `stackchan` MCP server at `/mcp`, open
//! to this machine only. A photo comes back through `/vision`, where a vision model describes it.
//! Protocol: the firmware's docs/websocket.md, docs/ota.md and docs/mcp-protocol.md.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::config::{StackchanSection, VoiceProvider, VoiceSection};
use crate::db::Db;
use crate::voice::{self, Ask, FRAME, Playback, RATE};

/// The robot's microphone rate.
const MIC_RATE: usize = 16_000;
/// Every Opus frame both ways: the firmware's `OPUS_FRAME_DURATION_MS`.
const FRAME_MS: u64 = 60;
const MIC_FRAME: usize = MIC_RATE * FRAME_MS as usize / 1000;
const SPEAKER_FRAME: usize = RATE * FRAME_MS as usize / 1000;
/// Frames sent ahead of real time when a reply starts, so relay and Wi-Fi jitter does not starve
/// the robot's decode queue (20 frames; it drops what does not fit).
const LEAD_FRAMES: usize = 5;
/// The robot takes audio only once its main loop has switched to speaking on `tts start`, and
/// that switch clears its queue: frames sent sooner are lost.
// ponytail: fixed delay, the robot sends no ack; raise it if replies start clipped.
const START_DELAY: Duration = Duration::from_millis(100);
/// Ticks with nothing to play before `tts stop`, so a reply that streams in slower than it plays
/// is not cut in two.
const QUIET_TICKS_TO_STOP: u32 = 8;
/// Longest a tool on the robot may take: a photo is taken, uploaded and described first.
const ROBOT_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the robot hears from mokuzu: well under its 120 s timeout and Cloudflare's 100 s.
const KEEP_AWAKE: Duration = Duration::from_secs(30);
/// How long the robot may say nothing, with no request running, before the conversation ends.
const QUIET_LIMIT: Duration = Duration::from_secs(60);
/// Fast models that read images, per voice provider.
const XAI_VISION: (&str, &str) = (
    "https://api.x.ai/v1/chat/completions",
    "grok-4.20-0309-non-reasoning",
);
const OPENAI_VISION: (&str, &str) = ("https://api.openai.com/v1/chat/completions", "gpt-4.1-mini");

/// The realtime model's instructions on the robot; `{language}` is filled in.
const PERSONA: &str = "You are Stack-chan, a small robot on the user's desk, talking with them \
through your speaker. Speak {language}, briefly and naturally, as a friendly companion. You have no \
tools of your own and know only the saved facts below about the user: for anything past small talk \
(questions, tasks, moving your head, your lights, looking through your camera, reminders, their \
notes, schedules, the web), call ask_mokuzu with their request, say a few words while it works, \
then tell them the answer in a sentence or two. Never make up what mokuzu found or did. If the \
answer says something waits for approval, tell them to approve it in Discord. When they say you \
can go or they are done talking, say a short goodbye and call hang_up.";

/// The running server; `set_ask` connects it to the agent once Discord is up.
pub struct Stackchan(Arc<Shared>);

impl Stackchan {
    /// Where requests from the robot run; until set, the robot is turned away.
    pub fn set_ask(&self, ask: Ask) {
        let _ = self
            .0
            .ask
            .set(one_at_a_time(ask, Arc::clone(&self.0.running)));
    }
}

/// Runs the robot's requests one at a time: one asked while another runs is refused, so the
/// robot does not pile up work that never finishes. A running request is not stopped when the
/// conversation drops; its answer still lands in the channel. `running` holds the request.
fn one_at_a_time(ask: Ask, running: Arc<Mutex<Option<String>>>) -> Ask {
    Arc::new(move |request: String, prompt: String| {
        let mut current = lock(&running);
        if let Some(earlier) = current.as_ref() {
            let busy = format!(
                "busy: still working on \"{earlier}\"; nothing new was started. Tell the user \
                 it has to finish first, then they can ask again."
            );
            return Box::pin(async move { Ok(busy) });
        }
        *current = Some(request.clone());
        let asked = ask(request, prompt);
        let running = Arc::clone(&running);
        // A dropped JoinHandle detaches, so the request runs on when the conversation ends.
        let task = tokio::spawn(async move {
            let answer = asked.await;
            *lock(&running) = None;
            answer
        });
        Box::pin(async move { task.await.context("the robot's request crashed")? })
    })
}

struct Shared {
    section: StackchanSection,
    voice: VoiceSection,
    db: Db,
    web: reqwest::Client,
    ask: OnceLock<Ask>,
    /// The robot's request mokuzu is working on, if any.
    running: Arc<Mutex<Option<String>>>,
    /// Chat completions endpoint and model that describe the robot's photos.
    vision: (String, String),
    /// Bearer the robot sends with photos; given to it in `initialize`.
    vision_token: String,
    /// The robot's tools as it last listed them, kept on disk: mokuzu lists MCP tools once at
    /// startup, usually before the robot has connected.
    // ponytail: the agent sees a new robot tool only after the next mokuzu restart.
    tools: Mutex<Vec<RobotTool>>,
    tools_path: PathBuf,
    robot: Mutex<Option<Robot>>,
}

/// A tool the robot serves, under its own (dotted) name.
#[derive(Clone, Serialize, Deserialize)]
struct RobotTool {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: serde_json::Map<String, Value>,
}

/// `name` as model tool names allow (letters, digits, _ and -): `self.camera.take_photo` is
/// offered as `self_camera_take_photo`.
fn exposed(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The connected robot: its socket, and its MCP requests waiting for an answer.
#[derive(Clone)]
struct Robot {
    session: String,
    out: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next_id: Arc<AtomicU64>,
}

impl Robot {
    fn send(&self, message: &Value) -> Result<()> {
        let mut message = message.clone();
        message["session_id"] = json!(self.session);
        self.out
            .send(Message::Text(message.to_string().into()))
            .ok()
            .context("Stack-chan disconnected")
    }

    /// One JSON-RPC request to the robot's MCP server; its `result`.
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (reply, answer) = oneshot::channel();
        lock(&self.pending).insert(id, reply);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&json!({"type": "mcp", "payload": request}))?;
        let payload = tokio::time::timeout(ROBOT_TIMEOUT, answer).await;
        lock(&self.pending).remove(&id);
        let payload = payload
            .ok()
            .with_context(|| format!("Stack-chan did not answer {method}"))?
            .context("Stack-chan disconnected")?;
        if let Some(error) = payload.get("error") {
            bail!(
                "{}",
                error["message"].as_str().unwrap_or("Stack-chan refused")
            );
        }
        Ok(payload["result"].clone())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts the robot's server on `[stackchan] port`, every interface; the tunnel to it (e.g.
/// Cloudflare) is `public_url`.
pub async fn listen(
    section: StackchanSection,
    voice: VoiceSection,
    db: Db,
    tools_path: PathBuf,
) -> Result<Stackchan> {
    let vision = match voice.provider {
        VoiceProvider::Xai => XAI_VISION,
        VoiceProvider::Openai => OPENAI_VISION,
    };
    let addr = SocketAddr::from(([0, 0, 0, 0], section.port));
    let shared = shared(section, voice, db, tools_path, vision.0, vision.1)?;
    serve(Arc::clone(&shared), addr).await?;
    Ok(Stackchan(shared))
}

fn shared(
    section: StackchanSection,
    voice: VoiceSection,
    db: Db,
    tools_path: PathBuf,
    vision_url: &str,
    vision_model: &str,
) -> Result<Arc<Shared>> {
    // A tools file that is missing or unreadable just means none known yet.
    let tools = std::fs::read(&tools_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    Ok(Arc::new(Shared {
        section,
        voice,
        db,
        web: reqwest::Client::builder()
            .timeout(ROBOT_TIMEOUT)
            .build()
            .context("failed to build the Stack-chan web client")?,
        ask: OnceLock::new(),
        running: Arc::default(),
        vision: (vision_url.to_owned(), vision_model.to_owned()),
        vision_token: crate::webhook::secret()?,
        tools: Mutex::new(tools),
        tools_path,
        robot: Mutex::new(None),
    }))
}

/// Binds `addr` and serves in the background; the address it got.
async fn serve(shared: Arc<Shared>, addr: SocketAddr) -> Result<SocketAddr> {
    let tools = Arc::clone(&shared);
    let mcp = StreamableHttpService::new(
        move || Ok(RobotTools(Arc::clone(&tools))),
        Arc::new(LocalSessionManager::default()),
        // Only loopback `Host`s, its default, so the tunnel never exposes the robot's tools.
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new()
        .route("/ota", post(ota))
        .route("/ws", get(socket))
        .route("/vision", post(vision))
        .nest_service("/mcp", mcp)
        .with_state(shared);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("Stack-chan cannot listen on {addr}"))?;
    let bound = listener.local_addr()?;
    tracing::info!("Stack-chan server on {bound}");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::warn!("Stack-chan server stopped: {err:#}");
        }
    });
    Ok(bound)
}

/// Whether the request comes from a robot in `[stackchan] devices` (its MAC as `Device-Id`).
fn known(shared: &Shared, headers: &HeaderMap) -> bool {
    let id = headers.get("device-id").and_then(|id| id.to_str().ok());
    id.is_some_and(|id| {
        shared
            .section
            .devices
            .iter()
            .any(|d| d.eq_ignore_ascii_case(id))
    })
}

/// The robot's boot check: no firmware update, and where its socket is.
async fn ota(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    if !known(&shared, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let url = &shared.section.public_url;
    let socket = match url.strip_prefix("https://") {
        Some(rest) => format!("wss://{rest}/ws"),
        None => format!("ws://{}/ws", url.trim_start_matches("http://")),
    };
    axum::Json(json!({
        "server_time": {"timestamp": chrono::Utc::now().timestamp_millis(), "timezone_offset": 0},
        // Never newer than what the robot runs, so it never updates itself.
        "firmware": {"version": "0.0.0", "url": ""},
        // The robot stores the token and sends it back; its Device-Id is what lets it in.
        "websocket": {"url": socket, "token": "stackchan"},
    }))
    .into_response()
}

async fn socket(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !known(&shared, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade.on_upgrade(move |socket| async move {
        if let Err(err) = converse(&shared, socket).await {
            tracing::warn!("Stack-chan conversation ended: {err:#}");
        }
    })
}

/// One connection: the hello, then nothing until the robot listens (its firmware connects ahead
/// of time, so a wake word is answered at once), then the conversation until either side ends
/// it, which closes the connection.
async fn converse(shared: &Arc<Shared>, socket: WebSocket) -> Result<()> {
    let (mut sink, mut stream) = socket.split();
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => {
                let hello: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                if hello["type"] == "hello" {
                    break;
                }
            }
            Some(Ok(_)) => {}
            Some(Err(err)) => return Err(err.into()),
            None => return Ok(()),
        }
    }
    let (out, mut outbox) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            let closing = matches!(message, Message::Close(_));
            if sink.send(message).await.is_err() || closing {
                break;
            }
        }
    });
    let robot = Robot {
        session: format!("{:016x}", crate::browser::random()),
        out: out.clone(),
        pending: Arc::default(),
        next_id: Arc::default(),
    };
    robot.send(&json!({
        "type": "hello",
        "transport": "websocket",
        "audio_params": {"format": "opus", "sample_rate": RATE, "channels": 1, "frame_duration": FRAME_MS},
    }))?;
    *lock(&shared.robot) = Some(robot.clone());
    tracing::info!("Stack-chan connected");

    let (frames_tx, frames) = mpsc::unbounded_channel();
    let playback = Arc::new(Mutex::new(Playback::default()));
    let (started, ended) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut tasks = vec![
        tokio::spawn(learn_tools(Arc::clone(shared), robot.clone())),
        tokio::spawn(keep_awake(Arc::clone(&shared.running), robot.clone())),
        tokio::spawn(listen_to(
            stream,
            frames_tx,
            Arc::clone(&playback),
            robot.clone(),
            Arc::clone(&started),
            Arc::clone(&ended),
        )),
    ];
    let talked = tokio::select! {
        () = ended.notified() => Ok(()),
        () = started.notified() => async {
            let ask = shared.ask.get().context("Discord is not connected yet")?;
            tracing::info!("Stack-chan listens");
            let memory = match shared.db.memories().await {
                Ok(entries) => entries.into_iter().map(|entry| entry.content).collect(),
                Err(err) => {
                    tracing::warn!("Stack-chan talks without memory: {err:#}");
                    Vec::new()
                }
            };
            let spoke = Arc::new(Mutex::new(Instant::now()));
            tasks.push(tokio::spawn(speak(
                Arc::clone(&playback),
                robot.clone(),
                Arc::clone(&spoke),
            )));
            tasks.push(tokio::spawn(end_when_quiet(
                spoke,
                Arc::clone(&shared.running),
                Arc::clone(&ended),
                QUIET_LIMIT,
            )));
            voice::talk(&shared.voice, PERSONA, &memory, frames, &playback, ask, &ended).await
        }.await,
    };

    for task in tasks {
        task.abort();
    }
    {
        let mut current = lock(&shared.robot);
        if current.as_ref().is_some_and(|r| r.session == robot.session) {
            *current = None;
        }
    }
    let _ = out.send(Message::Close(None));
    let _ = writer.await;
    tracing::info!("Stack-chan disconnected");
    talked
}

/// The robot's side of the socket: its microphone to `frames`, MCP answers to their requests, and
/// `abort` (it was interrupted) to `playback`. Fires `started` when it first listens and `ended`
/// when the socket closes.
async fn listen_to(
    mut stream: futures::stream::SplitStream<WebSocket>,
    frames: mpsc::UnboundedSender<Option<Vec<i16>>>,
    playback: Arc<Mutex<Playback>>,
    robot: Robot,
    started: Arc<Notify>,
    ended: Arc<Notify>,
) {
    let mut decoder = match opus2::Decoder::new(MIC_RATE as u32, opus2::Channels::Mono) {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::warn!("Stack-chan's microphone cannot be decoded: {err}");
            return ended.notify_one();
        }
    };
    let mut pcm = [0i16; MIC_FRAME];
    let mut listening = false;
    let listens = |listening: &mut bool| {
        if !std::mem::replace(listening, true) {
            started.notify_one();
        }
    };
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(opus) => match decoder.decode(&opus, &mut pcm, false) {
                Ok(samples) => {
                    listens(&mut listening);
                    for frame in upsample(&pcm[..samples]).chunks(FRAME) {
                        let _ = frames.send(Some(frame.to_vec()));
                    }
                }
                Err(err) => tracing::debug!("bad Opus frame from Stack-chan: {err}"),
            },
            Message::Text(text) => {
                let message: Value = serde_json::from_str(text.as_str()).unwrap_or_default();
                match message["type"].as_str() {
                    Some("mcp") => {
                        let payload = &message["payload"];
                        let waiting = payload["id"]
                            .as_u64()
                            .and_then(|id| lock(&robot.pending).remove(&id));
                        if let Some(waiting) = waiting {
                            let _ = waiting.send(payload.clone());
                        }
                    }
                    Some("abort") => {
                        voice::lock(&playback).interrupt();
                    }
                    // Sent as the robot starts listening, a moment before its first frame.
                    Some("listen") if message["state"] != "stop" => listens(&mut listening),
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    ended.notify_one();
}

/// 16 kHz to `RATE` by linear interpolation within the frame.
// ponytail: per-frame interpolation leaves a tiny step at frame edges; fine for speech.
fn upsample(pcm: &[i16]) -> Vec<i16> {
    let out = pcm.len() * RATE / MIC_RATE;
    (0..out)
        .map(|i| {
            let pos = i as f64 * MIC_RATE as f64 / RATE as f64;
            let at = pos as usize;
            let a = f64::from(pcm[at.min(pcm.len() - 1)]);
            let b = f64::from(pcm[(at + 1).min(pcm.len() - 1)]);
            (a + (b - a) * (pos - at as f64)) as i16
        })
        .collect()
}

/// Plays `playback` on the robot, 60 ms Opus frames in real time, each reply between `tts start`
/// and `tts stop`; `spoke` is when it last had something to play.
async fn speak(playback: Arc<Mutex<Playback>>, robot: Robot, spoke: Arc<Mutex<Instant>>) {
    let mut encoder =
        match opus2::Encoder::new(RATE as u32, opus2::Channels::Mono, opus2::Application::Voip) {
            Ok(encoder) => encoder,
            Err(err) => return tracing::warn!("Stack-chan's speaker cannot be encoded: {err}"),
        };
    let mut send = |pcm: &[f32]| -> Result<()> {
        let opus = encoder.encode_vec_float(pcm, 4000)?;
        robot
            .out
            .send(Message::Binary(opus.into()))
            .ok()
            .context("Stack-chan disconnected")
    };
    let mut tick = tokio::time::interval(Duration::from_millis(FRAME_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pcm = [0f32; SPEAKER_FRAME];
    let (mut speaking, mut quiet) = (false, 0);
    loop {
        tick.tick().await;
        if voice::lock(&playback).pull(&mut pcm) == 0 {
            quiet += 1;
            if speaking && quiet >= QUIET_TICKS_TO_STOP {
                speaking = false;
                if robot
                    .send(&json!({"type": "tts", "state": "stop"}))
                    .is_err()
                {
                    return;
                }
            }
            continue;
        }
        quiet = 0;
        *lock(&spoke) = Instant::now();
        let sent = if speaking {
            send(&pcm)
        } else {
            speaking = true;
            let _ = robot.send(&json!({"type": "tts", "state": "start"}));
            tokio::time::sleep(START_DELAY).await;
            let mut sent = send(&pcm);
            for _ in 1..LEAD_FRAMES {
                if sent.is_err() || voice::lock(&playback).pull(&mut pcm) == 0 {
                    break;
                }
                sent = send(&pcm);
            }
            tick.reset();
            sent
        };
        if let Err(err) = sent {
            return tracing::debug!("Stack-chan playback ended: {err:#}");
        }
    }
}

/// Ends the conversation once the robot said nothing for `limit` with no request running, so it
/// does not go on listening to the room: the robot returns to its wake word.
async fn end_when_quiet(
    spoke: Arc<Mutex<Instant>>,
    running: Arc<Mutex<Option<String>>>,
    ended: Arc<Notify>,
    limit: Duration,
) {
    let mut ticks = tokio::time::interval(limit / 10);
    loop {
        ticks.tick().await;
        if lock(&running).is_some() {
            // The answer is said in this conversation, however long the request takes.
            *lock(&spoke) = Instant::now();
        } else if lock(&spoke).elapsed() >= limit {
            tracing::info!("Stack-chan was quiet; ending the conversation");
            return ended.notify_one();
        }
    }
}

/// Something for the robot to receive every `KEEP_AWAKE`: its firmware takes a connection that
/// was silent for 120 s as dead (xiaozhi's `Protocol::IsTimeout`), and Cloudflare closes one
/// after 100 s. While a request runs it is a thinking face.
async fn keep_awake(running: Arc<Mutex<Option<String>>>, robot: Robot) {
    let mut ticks = tokio::time::interval(KEEP_AWAKE);
    loop {
        ticks.tick().await;
        let message = if lock(&running).is_some() {
            json!({"type": "llm", "emotion": "thinking"})
        } else {
            json!({"type": "llm"})
        };
        if robot.send(&message).is_err() {
            return;
        }
    }
}

/// MCP handshake with the robot, which also tells it where to send photos, then its tools.
async fn learn_tools(shared: Arc<Shared>, robot: Robot) {
    let learned = async {
        let vision = json!({"url": format!("{}/vision", shared.section.public_url), "token": shared.vision_token});
        robot
            .request("initialize", json!({"capabilities": {"vision": vision}}))
            .await?;
        let mut tools: Vec<RobotTool> = Vec::new();
        let mut cursor = String::new();
        loop {
            let page = robot
                .request(
                    "tools/list",
                    json!({"cursor": cursor, "withUserTools": false}),
                )
                .await?;
            tools.extend(serde_json::from_value::<Vec<RobotTool>>(
                page["tools"].clone(),
            )?);
            cursor = page["nextCursor"].as_str().unwrap_or_default().to_owned();
            if cursor.is_empty() {
                break;
            }
        }
        std::fs::write(&shared.tools_path, serde_json::to_vec(&tools)?)?;
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        tracing::info!("Stack-chan offers {}", names.join(", "));
        *lock(&shared.tools) = tools;
        anyhow::Ok(())
    };
    if let Err(err) = learned.await {
        tracing::warn!("Stack-chan's tools are unknown: {err:#}");
    }
}

/// A photo from the robot's camera (multipart `question` and `file`), described by the vision
/// model; the robot hands the text back as its `take_photo` result.
async fn vision(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Response {
    let bearer = format!("Bearer {}", shared.vision_token);
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(bearer.as_str()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (mut question, mut jpeg) = (String::new(), None);
    while let Ok(Some(field)) = form.next_field().await {
        match field.name() {
            Some("question") => question = field.text().await.unwrap_or_default(),
            Some("file") => jpeg = field.bytes().await.ok(),
            _ => {}
        }
    }
    let Some(jpeg) = jpeg else {
        return (StatusCode::BAD_REQUEST, "no photo").into_response();
    };
    match describe(&shared, &question, &jpeg).await {
        Ok(text) => text.into_response(),
        Err(err) => {
            tracing::warn!("Stack-chan's photo was not described: {err:#}");
            (StatusCode::BAD_GATEWAY, "vision failed").into_response()
        }
    }
}

async fn describe(shared: &Shared, question: &str, jpeg: &[u8]) -> Result<String> {
    let question = if question.trim().is_empty() {
        "What is in this photo?"
    } else {
        question
    };
    let image = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let (url, model) = &shared.vision;
    let body: Value = shared
        .web
        .post(url)
        .bearer_auth(shared.voice.bearer().await?)
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{image}")}},
                {"type": "text", "text": format!("{question}\nAnswer briefly in {}.", shared.voice.language)},
            ]}],
        }))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("vision request failed")?
        .json()
        .await
        .context("vision answer unreadable")?;
    body["choices"][0]["message"]["content"]
        .as_str()
        .map(str::to_owned)
        .context("vision answer had no text")
}

/// The robot's tools as an MCP server, so mokuzu's agent calls them like any other server's.
#[derive(Clone)]
struct RobotTools(Arc<Shared>);

impl ServerHandler for RobotTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = lock(&self.0.tools)
            .iter()
            .map(|tool| {
                Tool::new(
                    exposed(&tool.name),
                    tool.description.clone(),
                    tool.input_schema.clone(),
                )
            })
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = lock(&self.0.tools)
            .iter()
            .find(|tool| exposed(&tool.name) == request.name)
            .map(|tool| tool.name.clone());
        let robot = lock(&self.0.robot).clone();
        let result = match (tool, robot) {
            (None, _) => Err(anyhow::anyhow!("Stack-chan has no tool {}", request.name)),
            (Some(_), None) => Err(anyhow::anyhow!("Stack-chan is not connected")),
            (Some(name), Some(robot)) => {
                let arguments = request.arguments.unwrap_or_default();
                robot
                    .request("tools/call", json!({"name": name, "arguments": arguments}))
                    .await
            }
        };
        Ok(match result {
            Ok(result) => {
                let text: Vec<&str> = result["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| block["text"].as_str())
                    .collect();
                let text = if text.is_empty() {
                    result.to_string()
                } else {
                    text.join("\n")
                };
                if result["isError"] == true {
                    CallToolResult::error(vec![ContentBlock::text(text)])
                } else {
                    CallToolResult::success(vec![ContentBlock::text(text)])
                }
            }
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!("{err:#}"))]),
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    const ROBOT: &str = "80:45:6b:56:0f:cc";
    const PHOTO: &str = "桌上有一個紅色杯子";

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mokuzu-stackchan-{}-{}",
            std::process::id(),
            crate::browser::random()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn tone(samples: usize, rate: usize) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / rate as f64).sin())
                    as i16
            })
            .collect()
    }

    /// A fake realtime API: records what it gets; once it has heard `reply_after` samples it says
    /// 0.3 s of audio and asks mokuzu to look left.
    async fn realtime(reply_after: usize) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("ws://{}/realtime", listener.local_addr().expect("addr"));
        let events: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = Arc::clone(&events);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(stream)
                        .await
                        .expect("accept");
                    let (mut heard, mut replied) = (0, false);
                    while let Some(Ok(WsMessage::Text(text))) = socket.next().await {
                        let event: Value = serde_json::from_str(text.as_str()).expect("json");
                        if event["type"] == "input_audio_buffer.append" {
                            let audio = event["audio"].as_str().unwrap_or_default();
                            heard += base64::engine::general_purpose::STANDARD
                                .decode(audio)
                                .expect("b64")
                                .len()
                                / 2;
                        }
                        lock(&seen).push(event);
                        if heard >= reply_after && !replied {
                            replied = true;
                            let pcm: Vec<u8> = tone(RATE * 3 / 10, RATE)
                                .iter()
                                .flat_map(|s| s.to_le_bytes())
                                .collect();
                            let delta = base64::engine::general_purpose::STANDARD.encode(pcm);
                            let audio = json!({"type": "response.output_audio.delta", "item_id": "i1", "delta": delta});
                            let call = json!({"type": "function_call", "name": "ask_mokuzu", "call_id": "c1",
                                "arguments": "{\"request\":\"往左看\"}"});
                            let done =
                                json!({"type": "response.done", "response": {"output": [call]}});
                            for event in [audio, done] {
                                socket
                                    .send(WsMessage::Text(event.to_string().into()))
                                    .await
                                    .expect("send");
                            }
                        }
                    }
                });
            }
        });
        (url, events)
    }

    /// A fake vision API that describes every photo as `PHOTO`, recording the requests.
    async fn vision_api() -> (String, Arc<Mutex<Vec<Value>>>) {
        let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |axum::Json(body): axum::Json<Value>| async move {
                lock(&seen).push(body);
                axum::Json(json!({"choices": [{"message": {"content": PHOTO}}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().expect("addr")
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, requests)
    }

    /// The server, talking to the fake APIs, with `ask` as the agent.
    async fn start(realtime: &str, vision: &str, ask: Ask) -> (SocketAddr, Arc<Shared>) {
        let voice: VoiceSection = toml::from_str(&format!(
            "provider = \"openai\"\napi_key = \"k\"\nurl = \"{realtime}\"\nmodel = \"m\"\nvoice = \"v\"\n\
             language = \"Traditional Chinese\"\nchannels = []\n"
        ))
        .expect("voice section");
        let section = StackchanSection {
            port: 0,
            public_url: "https://stackchan.example.com".to_owned(),
            channel: 1,
            devices: vec![ROBOT.to_owned()],
        };
        let dir = temp_dir();
        let db = Db::open(&dir.join("test.db")).expect("db");
        let shared = shared(
            section,
            voice,
            db,
            dir.join("tools.json"),
            vision,
            "vision-model",
        )
        .expect("shared");
        shared.ask.set(ask).ok().expect("ask set once");
        let addr = serve(Arc::clone(&shared), SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("serve");
        (addr, shared)
    }

    /// What the fake robot saw: JSON messages and Opus frames, in order.
    #[derive(Default)]
    struct Seen {
        json: Vec<Value>,
        frames: usize,
    }

    /// A fake Stack-chan: says hello, answers MCP like the firmware (one tool, take_photo, which
    /// uploads to the vision URL it was given), and records the rest.
    async fn robot(addr: SocketAddr) -> (mpsc::UnboundedSender<WsMessage>, Arc<Mutex<Seen>>) {
        let mut request = format!("ws://{addr}/ws")
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("device-id", ROBOT.parse().expect("header"));
        let (socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("connect");
        let (mut sink, mut stream) = socket.split();
        let (out, mut outbox) = mpsc::unbounded_channel::<WsMessage>();
        tokio::spawn(async move {
            while let Some(message) = outbox.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        });
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let (record, reply) = (Arc::clone(&seen), out.clone());
        tokio::spawn(async move {
            let mut upload: Option<(String, String)> = None;
            while let Some(Ok(message)) = stream.next().await {
                let text = match message {
                    WsMessage::Binary(_) => {
                        lock(&record).frames += 1;
                        continue;
                    }
                    WsMessage::Text(text) => text,
                    _ => continue,
                };
                let message: Value = serde_json::from_str(text.as_str()).expect("json");
                lock(&record).json.push(message.clone());
                let payload = &message["payload"];
                let result = match payload["method"].as_str() {
                    Some("initialize") => {
                        let vision = &payload["params"]["capabilities"]["vision"];
                        upload = Some((
                            vision["url"].as_str().unwrap_or_default().to_owned(),
                            vision["token"].as_str().unwrap_or_default().to_owned(),
                        ));
                        json!({"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}})
                    }
                    Some("tools/list") => json!({"nextCursor": "", "tools": [{
                        "name": "self.camera.take_photo", "description": "Take a photo",
                        "inputSchema": {"type": "object", "properties": {"question": {"type": "string"}}},
                    }]}),
                    Some("tools/call") => {
                        // Like the firmware's Explain(): multipart question + camera.jpg.
                        let (url, token) = upload.clone().expect("initialized");
                        let local =
                            url.replace("https://stackchan.example.com", &format!("http://{addr}"));
                        let form = reqwest::multipart::Form::new()
                            .text(
                                "question",
                                payload["params"]["arguments"]["question"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                            )
                            .part(
                                "file",
                                reqwest::multipart::Part::bytes(vec![0xff, 0xd8, 0xff, 0xd9])
                                    .file_name("camera.jpg"),
                            );
                        let answer = reqwest::Client::new()
                            .post(local)
                            .bearer_auth(token)
                            .multipart(form)
                            .send()
                            .await
                            .expect("upload")
                            .text()
                            .await
                            .expect("text");
                        json!({"content": [{"type": "text", "text": answer}], "isError": false})
                    }
                    _ => continue,
                };
                let answer = json!({"type": "mcp", "payload": {"jsonrpc": "2.0", "id": payload["id"], "result": result}});
                let _ = reply.send(WsMessage::Text(answer.to_string().into()));
            }
        });
        let hello = json!({"type": "hello", "version": 1, "features": {"mcp": true}, "transport": "websocket",
            "audio_params": {"format": "opus", "sample_rate": MIC_RATE, "channels": 1, "frame_duration": FRAME_MS}});
        out.send(WsMessage::Text(hello.to_string().into()))
            .expect("hello");
        (out, seen)
    }

    fn tts(seen: &Seen) -> Vec<String> {
        seen.json
            .iter()
            .filter(|m| m["type"] == "tts")
            .map(|m| m["state"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn no_ask() -> Ask {
        Arc::new(|_, _| Box::pin(async { Ok(String::new()) }))
    }

    #[tokio::test]
    async fn only_known_robots_get_the_socket_which_is_the_public_one() {
        let (realtime, _) = realtime(usize::MAX).await;
        let (addr, _) = start(&realtime, "http://unused", no_ask()).await;
        let web = reqwest::Client::new();
        let ota = |id: &'static str| {
            web.post(format!("http://{addr}/ota"))
                .header("device-id", id)
                .body("{}")
                .send()
        };
        let answer: Value = ota(ROBOT).await.expect("ota").json().await.expect("json");
        assert_eq!(answer["websocket"]["url"], "wss://stackchan.example.com/ws");
        assert_eq!(answer["firmware"]["version"], "0.0.0", "never an update");
        assert_eq!(
            ota("00:00:00:00:00:00").await.expect("ota").status(),
            StatusCode::FORBIDDEN
        );
        let stranger = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await;
        assert!(
            stranger.is_err(),
            "a socket without a known Device-Id is refused"
        );
    }

    #[tokio::test]
    async fn the_robot_talks_with_the_agent_through_the_realtime_model() {
        let (realtime, events) = realtime(7200).await;
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let record = Arc::clone(&asked);
        let ask: Ask = Arc::new(move |request, _| {
            lock(&record).push(request);
            Box::pin(async { Ok("好，往左看了".to_owned()) })
        });
        let (addr, _) = start(&realtime, "http://unused", ask).await;
        let (out, seen) = robot(addr).await;
        until("the hello", || {
            lock(&seen).json.iter().any(|m| m["type"] == "hello")
        })
        .await;
        let hello = lock(&seen)
            .json
            .iter()
            .find(|m| m["type"] == "hello")
            .cloned()
            .expect("hello");
        assert_eq!(
            hello["audio_params"]["sample_rate"], RATE,
            "replies come at the model's rate"
        );
        // The firmware connects ahead of the wake word: only listening starts the model.
        until("the robot's tools", || {
            lock(&seen)
                .json
                .iter()
                .any(|m| m["payload"]["method"] == "tools/list")
        })
        .await;
        assert!(lock(&events).is_empty(), "no session while it only waits");
        let listen = json!({"type": "listen", "state": "start", "mode": "realtime"});
        out.send(WsMessage::Text(listen.to_string().into()))
            .expect("listen");
        until("the session", || !lock(&events).is_empty()).await;
        let session = lock(&events)[0].clone();
        assert_eq!(session["type"], "session.update");
        let instructions = session["session"]["instructions"]
            .as_str()
            .unwrap_or_default();
        assert!(
            instructions.contains("Stack-chan") && instructions.contains("Traditional Chinese"),
            "{instructions}"
        );

        // 5 frames of 60 ms at 16 kHz: 7200 samples at 24 kHz reach the model.
        let mut encoder = opus2::Encoder::new(
            MIC_RATE as u32,
            opus2::Channels::Mono,
            opus2::Application::Voip,
        )
        .expect("encoder");
        for frame in tone(MIC_FRAME * 5, MIC_RATE).chunks(MIC_FRAME) {
            let opus = encoder.encode_vec(frame, 4000).expect("encode");
            out.send(WsMessage::Binary(opus.into())).expect("send");
        }
        until("the reply played", || {
            tts(&lock(&seen)) == ["start", "stop"]
        })
        .await;
        let heard: usize = lock(&events)
            .iter()
            .filter(|e| e["type"] == "input_audio_buffer.append")
            .map(|e| {
                base64::engine::general_purpose::STANDARD
                    .decode(e["audio"].as_str().unwrap_or_default())
                    .expect("b64")
                    .len()
                    / 2
            })
            .sum();
        assert_eq!(heard, 7200);
        assert_eq!(lock(&seen).frames, 5, "0.3 s of reply in 60 ms frames");

        until("the agent's answer", || {
            lock(&events).iter().any(|e| e["type"] == "response.create")
        })
        .await;
        assert_eq!(*lock(&asked), ["往左看"]);
        let output = lock(&events)
            .iter()
            .find(|e| e["type"] == "conversation.item.create")
            .cloned()
            .expect("output");
        assert_eq!(output["item"]["output"], "好，往左看了");
    }

    #[tokio::test]
    async fn a_request_still_running_is_abandoned_when_the_robot_leaves() {
        /// Marks the request dropped, as the agent's side sees it: its turn then stops.
        struct Abandoned(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Abandoned {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let (realtime, _) = realtime(7200).await;
        let (asked, abandoned): (Arc<std::sync::atomic::AtomicBool>, _) =
            (Arc::default(), Arc::default());
        let (on_ask, on_drop) = (Arc::clone(&asked), Arc::clone(&abandoned));
        let ask: Ask = Arc::new(move |_, _| {
            on_ask.store(true, Ordering::SeqCst);
            let guard = Abandoned(Arc::clone(&on_drop));
            Box::pin(async move {
                let _guard = guard;
                std::future::pending::<Result<String>>().await
            })
        });
        let (addr, _) = start(&realtime, "http://unused", ask).await;
        let (out, _) = robot(addr).await;
        let mut encoder = opus2::Encoder::new(
            MIC_RATE as u32,
            opus2::Channels::Mono,
            opus2::Application::Voip,
        )
        .expect("encoder");
        for frame in tone(MIC_FRAME * 5, MIC_RATE).chunks(MIC_FRAME) {
            let opus = encoder.encode_vec(frame, 4000).expect("encode");
            out.send(WsMessage::Binary(opus.into())).expect("send");
        }
        until("the request", || asked.load(Ordering::SeqCst)).await;
        assert!(!abandoned.load(Ordering::SeqCst), "still waited on");
        out.send(WsMessage::Close(None)).expect("close");
        until("the request to be abandoned", || {
            abandoned.load(Ordering::SeqCst)
        })
        .await;
    }

    #[tokio::test]
    async fn the_agent_uses_the_robots_camera_through_its_mcp_server() {
        let (realtime, _) = realtime(usize::MAX).await;
        let (vision, described) = vision_api().await;
        let (addr, shared) = start(&realtime, &vision, no_ask()).await;
        let (_out, seen) = robot(addr).await;
        until("the robot's tools", || !lock(&shared.tools).is_empty()).await;

        let server = crate::config::McpServer {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(format!("http://127.0.0.1:{}/mcp", addr.port())),
            token: None,
            approve: false,
            on_demand: false,
            when: String::new(),
        };
        let mcp =
            crate::mcp::Mcp::connect(&BTreeMap::from([("stackchan".to_owned(), server)]), None)
                .await;
        let names: Vec<String> = mcp
            .unapproved_tools()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            names,
            ["stackchan__self_camera_take_photo"],
            "dotted names become tool-safe"
        );

        let answer = mcp
            .call_unapproved(
                "stackchan__self_camera_take_photo",
                &json!({"question": "桌上有什麼？"}),
            )
            .await
            .expect("a stackchan tool");
        assert_eq!(answer, PHOTO);
        let call = lock(&seen)
            .json
            .iter()
            .find(|m| m["payload"]["method"] == "tools/call")
            .cloned()
            .expect("tools/call");
        assert_eq!(
            call["payload"]["params"]["name"], "self.camera.take_photo",
            "the robot's own name"
        );
        let request = lock(&described)[0].clone();
        assert_eq!(request["model"], "vision-model");
        assert_eq!(
            request["messages"][0]["content"][0]["image_url"]["url"],
            "data:image/jpeg;base64,/9j/2Q=="
        );
        assert!(lock(&shared.robot).is_some());
    }

    #[tokio::test]
    async fn a_photo_without_the_robots_token_is_refused() {
        let (realtime, _) = realtime(usize::MAX).await;
        let (addr, _) = start(&realtime, "http://unused", no_ask()).await;
        let form =
            reqwest::multipart::Form::new().part("file", reqwest::multipart::Part::bytes(vec![1]));
        let refused = reqwest::Client::new()
            .post(format!("http://{addr}/vision"))
            .bearer_auth("guess")
            .multipart(form)
            .send()
            .await
            .expect("post");
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn mic_frames_become_model_rate() {
        assert_eq!(upsample(&[0; MIC_FRAME]).len(), SPEAKER_FRAME);
        assert_eq!(
            upsample(&[0, 300]),
            [0, 200, 300],
            "interpolated, last sample held"
        );
        assert_eq!(
            exposed("self.robot.set_head_angles"),
            "self_robot_set_head_angles"
        );
    }

    #[tokio::test]
    async fn one_request_at_a_time_kept_awake_and_it_outlives_the_conversation() {
        let done = Arc::new(Notify::new());
        let running: Arc<Mutex<Option<String>>> = Arc::default();
        let wait = Arc::clone(&done);
        let ask = one_at_a_time(
            Arc::new(move |request, _| {
                let wait = Arc::clone(&wait);
                Box::pin(async move {
                    if request == "slow" {
                        wait.notified().await;
                    }
                    Ok(format!("did {request}"))
                })
            }),
            Arc::clone(&running),
        );
        let slow = ask("slow".to_owned(), String::new());
        let busy = ask("next".to_owned(), String::new()).await.expect("answer");
        assert!(busy.starts_with("busy:") && busy.contains("slow"), "{busy}");

        let (out, mut outbox) = mpsc::unbounded_channel();
        let robot = Robot {
            session: "s".to_owned(),
            out,
            pending: Arc::default(),
            next_id: Arc::default(),
        };
        let awake = tokio::spawn(keep_awake(Arc::clone(&running), robot));
        let Some(Message::Text(text)) = outbox.recv().await else {
            panic!("a message while the request runs");
        };
        let sent: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            (sent["type"].as_str(), sent["session_id"].as_str()),
            (Some("llm"), Some("s"))
        );
        assert_eq!(sent["emotion"], "thinking");

        // Quiet does not end the conversation while the request runs, only after it.
        let ended = Arc::new(Notify::new());
        let quiet = tokio::spawn(end_when_quiet(
            Arc::new(Mutex::new(Instant::now())),
            Arc::clone(&running),
            Arc::clone(&ended),
            Duration::from_millis(50),
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!quiet.is_finished(), "the answer is still to be said");
        awake.abort();

        drop(slow); // the conversation ended
        done.notify_one();
        until("the request to finish", || lock(&running).is_none()).await;
        tokio::time::timeout(Duration::from_secs(10), ended.notified())
            .await
            .expect("quiet ends the conversation once nothing runs");
        let answer = ask("next".to_owned(), String::new()).await.expect("answer");
        assert_eq!(
            answer, "did next",
            "a new request is taken once the last one finished"
        );
    }
}
