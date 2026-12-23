<p align="center">
  <img src="assets/icon.png" alt="mokuzu, a self-hosted AI agent for Discord" width="200">
</p>

# mokuzu: a self-hosted AI agent for Discord

<p align="center">
  <a href="https://github.com/xianyuntang/mokuzu/releases/latest"><img src="https://img.shields.io/github/v/release/xianyuntang/mokuzu" alt="Latest release"></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue" alt="License: MIT or Apache-2.0"></a>
  <img src="https://img.shields.io/badge/built%20with-Rust-orange" alt="Built with Rust">
  <img src="https://img.shields.io/badge/runs%20on-Raspberry%20Pi-c51a4a" alt="Runs on Raspberry Pi">
</p>

Mokuzu is an open-source personal AI assistant that runs on your own machine, such as a
Raspberry Pi, and talks with you as a Discord bot, in text and in voice channels. It reads files
and web pages, searches the web, remembers what you tell it, calls tools on MCP servers such as
Linear or GitHub, runs code in a sandbox, and runs scheduled jobs and webhooks. It works with
Claude through the Anthropic API, the models on OpenCode Go or OpenRouter, or GitHub Copilot,
OpenAI ChatGPT, and SuperGrok or X Premium (Grok) subscriptions through OAuth. It is one Rust binary.

Mokuzu's own tools only read, except that it can write files, and run code in a sandbox, in its
own workspace folder.
Anything else that changes something (an MCP call or a settings change) asks you first, or goes
past a reviewer model in auto mode.

## Features

- **Discord-native**: DMs, server channels, a thread per conversation, slash commands, approval
  buttons, and an allow list so it answers only you.
- **Voice chat**: talk with it in a Discord voice channel through OpenAI's Realtime API or Grok
  Voice on a SuperGrok or X Premium subscription; voice
  messages are transcribed.
- **Memory**: notes and skills about you, shared by every conversation, plus search over past
  conversations, in any language including Chinese and Japanese.
- **Tools**: web search (SearXNG or Brave), web pages, PDF, Word, and PowerPoint files, and any
  [MCP](https://modelcontextprotocol.io) server.
- **Sandboxed code**: Python and shell in a bubblewrap sandbox with no network, for data analysis,
  charts, and file conversion.
- **Automation**: cron jobs, reminders, and webhooks; a repeating job can watch for something
  (a merge, a price, a notice) and stay quiet until it happens.
- **Agent swarm**: `/cast` sends out up to 10 subagents at once for broad research.
- **Safe by default**: no shell on your machine; actions that change things wait for your
  approval, or for a reviewer model in auto mode.
- **Small and self-hosted**: one binary, a SQLite database, and a background service on Linux
  or macOS.

## Why mokuzu

If you want a personal AI agent like OpenClaw but would rather not give a model a shell on your
machine, mokuzu takes the other road: it reads freely, writes only to its own workspace, and asks
before anything else. It is built for Discord first: one bot that is yours alone, in DMs,
server threads, and voice channels.

The name comes from the Japanese name for the mitten crab, whose hairy claws look like they hold
a tuft of seaweed scraps.

## Install

Linux on arm64 or x86_64 (glibc 2.35 or newer), e.g. a Raspberry Pi. Elsewhere, build from source with
`cargo install --git https://github.com/xianyuntang/mokuzu mokuzu`.

```sh
curl -fsSL https://raw.githubusercontent.com/xianyuntang/mokuzu/main/install.sh | sh
```

The script downloads the release for your platform, checks its SHA-256, and puts `mokuzu` in
`~/.local/bin`. Options:

| Variable | Default | Meaning |
| --- | --- | --- |
| `MOKUZU_VERSION` | latest | Release tag to install, e.g. `v0.1.0` |
| `MOKUZU_INSTALL_DIR` | `~/.local/bin` | Where the binary goes |
| `MOKUZU_DEPS` | `1` | `0` skips the system packages below |

On a first install with apt (Debian, Ubuntu, Raspberry Pi OS), the script installs the
system packages the optional tools need, with `sudo`: `bubblewrap` and Python libraries for
`run_code`, `fonts-noto-cjk` for charts with Chinese or Japanese text, `xvfb`, `matchbox-window-manager`, `ffmpeg`, and `xdotool` for the
browser desktop and its live view, and `nodejs`, `npm`, and [uv](https://docs.astral.sh/uv/) for
MCP servers started with `npx` or `uvx`, and the Firefox of the bundled [browser](#browser). Run `mokuzu install` again afterwards so the background
service finds them.

To upgrade later, run `mokuzu update`. It reinstalls the latest release over the current binary
and restarts the background service if one is installed.

### Upgrading from mitten

Mokuzu was called mitten before 0.5.0. Run `mitten update`, or the install command above, and
`mitten` becomes another name for `mokuzu`. Its first start moves `~/.config/mitten` and
`~/.local/share/mitten` to the mokuzu paths, and replaces mitten's background service with
mokuzu's. Installs made with `cargo install` need `cargo install` again and one `mokuzu` run.

Or build from source with Rust 1.95 or newer:

```sh
cargo install --git https://github.com/xianyuntang/mokuzu mokuzu
```

### Docker

The image at `ghcr.io/xianyuntang/mokuzu` (arm64 and x86_64) comes with every package the
optional tools need. Put [compose.yaml](compose.yaml) in a folder, then:

```sh
docker compose run --rm mokuzu configure        # writes ./config/config.toml
docker compose run --rm mokuzu login chatgpt    # only for a subscription sign-in
docker compose up -d
docker compose logs -f
```

The config and OAuth sign-ins live in `./config`, and the database, workspace, and browser
profile in `./data`. The compose file uses host networking, so the `/browser` link carries this
machine's address (Linux only), and relaxes Docker's seccomp and AppArmor profiles so
bubblewrap can make the `run_code` sandbox; without that, `run_code` is not offered. In the
container `/restart` exits mokuzu and `restart: unless-stopped` starts it again. To upgrade, run
`docker compose pull && docker compose up -d`; `mokuzu update` does not apply. `docker build .`
builds the image from a checkout.

## Quick start

```sh
mokuzu configure   # full-screen setup; ←/→ switch pages, Save on any page
mokuzu install     # run the Discord bot in the background
```

`mokuzu configure` writes `~/.config/mokuzu/config.toml`. Its **Discord** page takes the bot token
and your user ID (see [Discord](#discord)), and its **Model** page your provider, API key, and
model: OpenCode Go, Anthropic, or OpenRouter with an API key, or GitHub Copilot, OpenAI ChatGPT, or xAI Grok with OAuth
(see below). Each provider keeps its own credentials, so switching between them never reuses
another provider's key. Those two pages are required; voice
calls, web search, MCP servers, and the rest are optional. `mokuzu` alone runs the bot in the
foreground, as `mokuzu serve` does.

### GitHub Copilot, OpenAI ChatGPT, and xAI Grok OAuth

On the **Model** page of `mokuzu configure`, select **GitHub Copilot (OAuth)**,
**OpenAI ChatGPT (OAuth)**, or **xAI Grok (xAI sign-in)** and choose **Sign in…** (or press
**Ctrl+L**). The setup screen
shows the verification URL and one-time code while you authorize in your browser. It returns
to the form when sign-in succeeds; **Esc** cancels sign-in and keeps your unsaved settings.
No API key is needed for these providers. **Sign out** forgets the sign-in so the next
**Sign in…** can use another account; if the background service holds the sign-in, configure
pauses it and starts it again when you leave.

You can also sign in from the command line before configuring the bot:

```sh
mokuzu login github-copilot   # GitHub Copilot (OAuth)
mokuzu login chatgpt          # OpenAI ChatGPT (OAuth); `login openai` is an alias
mokuzu login xai              # xAI Grok, on a SuperGrok or X Premium subscription
mokuzu configure
mokuzu install
```

Each login prints a verification URL and a one-time code. Open that URL in your browser and
authorize your account. ChatGPT may require enabling device code authorization in its security
settings. You need a subscription and access to the selected model; the preset list is a
starting point, and **Custom…** accepts other model IDs your account can use.

These integrations use the Copilot API and the ChatGPT Codex subscription backend through
[Rig's built-in providers](https://docs.rs/rig-core/0.47.2/rig_core/providers/index.html).
Rig handles device-code polling, cached access tokens, and token renewal. Copilot defaults to
Responses for GPT-5.6, GPT-6, and Codex models and Chat Completions for others; **Advanced → API
format** can override that choice. ChatGPT uses Responses with streaming and no server
storage. xAI Grok uses xAI's Responses API with the same sign-in as Grok Voice, so one
`mokuzu login xai` covers both. Mokuzu continues to execute tools through its own approval and
sandbox mechanisms. Voice calls take an OpenAI API key, or the xAI sign-in below.

Credentials are kept in `oauth/github-copilot/` and `oauth/chatgpt/` beside the selected config
file, with directories readable only by the owner (`0700`) and credential files `0600`.
For a separate config, use the same `--config /path/to/config.toml` for login, configure, and
serve. Use separate config directories for separate accounts or bot instances.
The background service never starts an interactive login; if authorization expires or
is revoked, run the corresponding `mokuzu login` command again.
Only one process may own a provider's credential directory at a time, so rotating refresh
tokens cannot race. Stop the running bot before signing in again; `mokuzu uninstall`, login,
then `mokuzu install` also does this using Mokuzu's service commands.

## Discord

Mokuzu can answer you in Discord, by DM or in any server channel it can read.

1. Create an application at the [Discord Developer Portal](https://discord.com/developers/applications),
   add a bot, and copy its token.
2. Under **Bot**, turn on **Message Content Intent**. Without it the bot cannot connect.
3. Invite the bot to your server with the permissions **View Channels**, **Send Messages**,
   **Send Messages in Threads**, **Create Public Threads**, **Read Message History**,
   **Add Reactions**, **Attach Files**, and **Embed Links**, plus **Connect** and **Speak** for
   voice calls.
4. Find your Discord user ID: turn on **Developer Mode** in Discord's settings, then right-click
   your name and choose **Copy User ID**.
5. Run `mokuzu configure`, open the **Discord** page, and enter the token and your user ID.
6. Run `mokuzu install` to keep the bot running in the background.

How it behaves:

- Mokuzu is a personal agent: only the user IDs you list are heard, and only they approve
  actions; everyone else is ignored, in DMs and in every server. List just yourself (and your
  other accounts, if any). For other people, run a separate mokuzu with its own config, bot,
  and database (`mokuzu --config <path> serve`), so nothing of yours is shared.
- A message in a server channel opens a thread, and each thread is its own conversation.
  Idle threads archive after an hour, or a week once a job posts there. Set `discord.threads = false` to answer in the channel
  instead, making the channel one conversation.
- Memory and skills are one set, shared by all threads, DMs, voice calls, and scheduled runs,
  whichever of your listed accounts you write from.
  Messages from different people are never merged into one turn.
- 👀 means received, ✅ done, ❌ failed. `/cast <request>` sends out a cast of crabs, `/browser` gives a link to a live view of mokuzu's desktop, `/stop` cuts short what mokuzu is doing in that conversation (💤 if nothing is running), and `/restart` runs `mokuzu restart`, cutting off whatever is running in every conversation (it needs the background service from `mokuzu install`). They show up in Discord's `/` menu, and typing them as text works too.
- Messages sent in quick succession, or while mokuzu is still answering, are merged and answered
  once.
- Images, text files (including the `message.txt` Discord makes from a long paste), and PDF,
  Word (`.docx`), and PowerPoint (`.pptx`) documents you attach go to the model; documents as
  their text, up to 50,000 characters. A PDF's first 3 pages also go as images, and the model can
  look at any other page with `view_pdf`, so it sees the tables, figures, and scanned pages its
  text misses. With `[voice]` set, voice messages and other audio files go as their transcript,
  made with OpenAI's `gpt-4o-mini-transcribe` in the call `language`, or with xAI's
  `grok-voice-transcribe-2.0`, which detects the language itself and writes Chinese in
  simplified script.
- Approvals show up as **Run** and **Deny** buttons.

### Voice calls

With a `[voice]` section (set it on the **Voice** page of `mokuzu configure`), send `/voice` in a
server while you are in one of its voice channels: mokuzu joins and talks with you through
OpenAI's Realtime API or Grok Voice. The realtime model keeps the conversation going
and hands anything past small talk to mokuzu's agent, along with what was said lately in the
call, which answers in the channel you sent `/voice` from, as text too, with approvals as buttons
there; the call reads the answer out. `/hangup`, leaving the channel, or telling mokuzu it can go
ends the call, and stops any request the agent is still working on for it, as does a request
taking over 10 minutes. You can talk over a reply to cut it short.

OpenAI takes an API key and bills audio per minute. Grok Voice runs on a SuperGrok or X Premium
subscription instead: pick **Grok Voice (xAI sign-in)** and choose **Sign in…** (or press
**Ctrl+L**), or run `mokuzu login xai`. The sign-in is kept in `oauth/xai/` beside the config,
like the subscription logins above, and renewed on its own. xAI decides which subscriptions may
use it; if calls fail with 403, the subscription is not one of them.

List voice channel IDs in `channels` to skip `/voice` there: mokuzu joins as soon as someone
allowed to talk to it joins one, and the agent answers in that channel's text chat.

The bot needs the **Connect** and **Speak** permissions in that voice channel. Discord's voice
end-to-end encryption (DAVE), which Discord requires, is new in the library mokuzu uses, and a
join sometimes cannot hear you. mokuzu cannot tell that from you not having spoken yet, so it
waits: if it does not answer you, or cannot be heard, leave and join again.

## Running in the background

```sh
mokuzu install     # launchd on macOS, a systemd user service on Linux
mokuzu restart     # after editing the config by hand
mokuzu uninstall
```

The service runs `mokuzu serve` and restarts it if it exits. `mokuzu install` records your
shell's `PATH`, so `npx` and `uvx` resolve the way they do in your terminal, whether
they come from Homebrew, asdf, nvm, or elsewhere. `mokuzu update` restarts it for you; run
`mokuzu install` again after installing new tools.

Logs:

- macOS: `~/Library/Logs/mokuzu.log`
- Linux: `journalctl --user -u mokuzu -f`

## Tools

[docs/tools.md](docs/tools.md) explains each tool in detail.

| Tool | What it does | Needs approval |
| --- | --- | --- |
| `read_file`, `list_dir` | Reads files, including the text of PDF, `.docx`, and `.pptx` documents up to 20 MB, and lists directories. Hidden paths (like `~/.ssh` or `.env`) and Mokuzu's own config and database are refused. | No |
| `fetch_url` | Reads a web page as text, or a linked PDF, `.docx`, or `.pptx` document up to 20 MB; a PDF's first 3 pages also come as images. Private network addresses are refused. | No |
| `view_pdf` | Shows the model pages of a local or linked PDF as images, up to 10 per call, for layout, tables, figures, and scans that the text misses. Same path and address rules as `read_file` and `fetch_url`. | No |
| `write_file` | Writes or appends to a text file in mokuzu's workspace (`workspace/` next to the database), the only place it can write; `read_file`, `list_dir`, and `send_file` reach it too, so it can hand you a CSV or report it made. | No |
| `run_code` | Runs Python 3 or shell code in a [bubblewrap](https://github.com/containers/bubblewrap) sandbox, for calculations, data analysis, file conversion, and charts. The sandbox sees the system's programs read-only, writes only to the workspace, and has no network and no view of your home folder or other processes; runs are killed after 60 seconds (up to 10 minutes if the model asks), and limited to 4 GB of memory. Python packages must be installed system-wide (e.g. `apt install python3-pandas python3-matplotlib`). Linux only: offered when `bwrap` is installed (`apt install bubblewrap`) and can make a sandbox, checked when `mokuzu serve` starts. | No |
| `send_file` | Sends a local file or a downloaded one (under 3 MB) as an attachment, e.g. an image the user asked to see. Same path and address rules as `read_file` and `fetch_url`. | No |
| `web_search` | Searches through your SearXNG instance or the Brave Search API (pick one in `mokuzu configure`), optionally only recent results (`time_range`), news sites (`category`), or a date span (`after`, `before`; on SearXNG only Google engines honor it). Results show their publish date when known. | No |
| `cast_crabs` | Cast of crabs mode (a group of crabs is a cast, and mokuzu is a mitten crab), modeled on Kimi's Agent Swarm and used when the model judges a task big enough, or whenever a message starts with `/cast <request>`. The model acts as an orchestrator and dispatches up to 10 named crabs per call, each with its own role and task, all running at once, while a live board shows what each one is doing. Crabs use only the read-only tools above, plus tools of MCP servers set to `approve = false`, and report back; the model sends more waves as needed and writes the answer. Needs web search configured. | No |
| `memory` | Saves short notes about you, loaded into every later conversation. | No |
| `search_history` | Searches messages that are no longer in context: earlier ones of the same conversation that a summary replaced, and messages and replies in other conversations (threads, DMs, voice calls, scheduled runs). Matches what the user and the model wrote, not tool output; Chinese and Japanese work without word splitting. Takes an optional date range and returns 10 matches a page, newest first. Messages saved before 0.5.32 are found only in their own conversation. | No |
| `skill` | Loads, saves, or removes skills: saved instructions for recurring tasks, kept in the database and shared by every conversation, like memory. Their names and descriptions are listed in every conversation; the model loads one when a task comes close to one, saves a finished multi-step task as a new one, and updates a skill when following it went wrong or you corrected it. Saving runs without asking and says what it saved. | Remove |
| `manual` | Searches this README and [docs/tools.md](docs/tools.md), built into the binary, so mokuzu can explain how its own features work (cron jobs, memory, approval, setup) from the docs instead of guessing. | No |
| `todo` | A step list the model writes before a task of 3 or more steps and ticks off as it works, shown as a live board in Discord. If the model tries to finish with steps still open, it is reminded once to finish or drop them. | No |
| `cron` | Schedules a named prompt to run later, once (`at`) or on a cron expression, in the config's `timezone` (restart `mokuzu serve` after changing it). Each run starts a fresh conversation and posts its reply in the Discord channel or thread where the job was made. Discord only; jobs run while `mokuzu serve` is up, and a run missed while it was down happens once on startup. Approval prompts during a run are denied unless approval is set to auto. A job's instructions are shown when it is made or changed; ask to change its instructions or timing, remove it, or give it a trial run now (posted where the job was made, schedule unchanged). To watch for something, ask for a repeating job that checks it: a run that replies exactly `NO_REPLY` posts nothing, so it speaks only once the thing happens, then removes its own job. | No |
| `webhook` | With `[webhook]` set, makes a named webhook: a secret URL, `http://<this machine>:<port>/hook/<secret>`, that outside services POST to. Each request runs the webhook's instructions with the request body (up to 64 KB, given to the model as untrusted data) in a fresh conversation, and posts the reply where the webhook was made. Requests to one webhook run one at a time. Approval prompts during a run are denied, even in auto mode. The port is on your local network; put a tunnel in front of it for services on the internet. Discord only. | No |
| `browser__*` | The [built-in browser](#browser): opens and works pages in a real Firefox, for signed-in sites and pages that block `fetch_url`. | With `[browser] approve = true` |
| `desktop` | Sees and uses the [virtual desktop](#browser) the browser draws on: screenshots, mouse clicks and drags, scrolling, keys, typing. Every call returns a screenshot. For what the `browser__*` tools can't reach, such as a captcha or a canvas. Offered only when the virtual desktop is up (needs `ffmpeg`, and `xdotool` to act). | With `[browser] approve = true` (screenshots never ask) |
| `settings` | Reads or changes the model and a few limits. | Yes |
| `use_server` | Opens an MCP server set to `on_demand = true`, whose tools are held back until a task calls for them. Offered only when there is one. | No |
| MCP tools | Any tool from the MCP servers you connect. | Yes, per server |

### MCP servers

Add servers on the **MCP** page of `mokuzu configure`, or in the config. Their tools reach the
model as `<server>__<tool>`.

```toml
# A remote server. Linear accepts a personal API key as the bearer token.
[mcp.servers.linear]
url = "https://mcp.linear.app/mcp"
token = "lin_api_..."

# A local server started with npx.
[mcp.servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "ghp_..." }
approve = true   # ask before each call
```

Servers connect once at startup and are shared by every conversation. Restart after changing
them.

A server meant for one kind of task can be kept out of the way the rest of the time: with
`on_demand = true`, the model sees only the server's name and its `when` text, and gets its
tools after opening it with `use_server`, for the rest of that conversation. Until then its
tools cannot be called, so they are not picked by mistake, and they take up no context. Crabs
cannot open one.

```toml
# A second browser, for the few things the built-in one cannot do.
[mcp.servers.chrome]
command = "npx"
args = ["-y", "chrome-devtools-mcp", "--browserUrl", "http://127.0.0.1:9222"]
approve = true
on_demand = true
when = "Only for Chrome extensions, or when the user asks for Chrome. Web pages go through browser__*."
```

### Browser

Mokuzu has a browser built in: it starts [invisible-playwright-mcp](https://github.com/feder-cr/invisible_playwright_mcp),
which drives a Firefox patched so sites see an ordinary browser, and keeps sign-ins in a
profile, `stealthfox/` next to the database. Its tools reach the model as `browser__<tool>`, on
demand: they stay out of the model's context until it opens the browser with `use_server`. It
is on by default; turn it off, or have it ask, under **Built-in browser** on the **MCP** page of
`mokuzu configure`, or in the config:

```toml
[browser]
enabled = true
approve = false
```

It needs [uv](https://docs.astral.sh/uv/) and its Firefox, which `install.sh` sets up along with
the other system packages, or by hand:

```sh
uvx --from invisible-playwright invisible-playwright fetch   # downloads its Firefox once
```

Its last Linux arm64 Firefox is firefox-55, so on arm64 (a Raspberry Pi) mokuzu runs the browser
on that release's core, and the download needs the same pin:
`uvx --from invisible-playwright --with "invisible-core<56" invisible-playwright fetch`.

Without them, mokuzu starts without a browser and logs why. With `approve = false` it browses
without asking, like `fetch_url`; `approve = true` puts each browser action to you, or to the
reviewer in auto mode. Configs that ran it as `[mcp.servers.browser]` move to the built-in one
on update, keeping `approve`; a config without that server keeps the browser off. The name
`browser` is reserved for it while it is on.

The server drives one page, so with `approve = false` each crab in a cast gets a browser of its
own instead of sharing one: started the first time the crab browses, from a copy of the profile
(so it has your sign-ins), and deleted when the crab reports. Nothing a crab does reaches
`stealthfox/`. Conversations still share the main browser.

On Linux without a screen, mokuzu starts a virtual Xvfb desktop (install `xvfb`, plus
`matchbox-window-manager` so popup windows fill the screen) and gives local
MCP servers its `DISPLAY` unless their `env` sets one, so a browser opened headed draws there.
`/browser` replies with a link to a live view of that desktop on your local network (port 22050,
or `[browser]` `viewer_port`). **Take control** there to use the desktop yourself, for a sign-in
or a captcha: clicks, scrolling, and keys go to it, and a text field takes typing from a phone or
an input method. Meanwhile the agent's browser and `desktop` actions wait until you **Hand back**, or for 30
seconds after the page closes. Anyone with the link can do the same, so share it with no one. The
view needs `ffmpeg`, and taking control `xdotool`. `[browser]` `width` and `height` set the desktop's size.
The `desktop` tool gives the model the same screen: it looks at screenshots (scaled down to fit
1280x800) and clicks, scrolls, and types with `xdotool`, asking first like the browser when
`[browser] approve = true`.

## Approval

Every action that needs approval shows you what will run. There are two modes:

- **Ask**: you approve each action.
- **Auto**: a reviewer model reads your request and the proposed action. Reading, and small
  changes you asked for, go ahead with a 🛡️ note. Anything that deletes, publishes, messages
  other people, changes permissions, touches many items, or that the reviewer is unsure about is
  put to you with its reason. A failed review also falls back to asking.

```toml
[approval]
mode = "auto"
model = "glm-5.3-flash"   # the reviewer; can be the main model
```

The model cannot turn on auto mode itself; only `mokuzu configure` or the config file can.

## Configuration

Everything lives in `~/.config/mokuzu/config.toml` (or pass `--config PATH`).
[`config.example.toml`](config.example.toml) documents every option, and `mokuzu configure`
can set each of them (the less common ones under **Advanced**). The file spells out every
setting; nothing falls back to a hidden default. Its `version` is the file's format: when an
update changes the format, mokuzu migrates the file on start, keeping the old one as
`config.toml.bak`. MCP servers you added by hand are kept as written. Most changes apply from the next
message; MCP servers, web search, and Discord need a restart.

## FAQ

### Can I run mokuzu on a Raspberry Pi?

Yes. The release binaries are built for Linux on arm64 and x86_64; arm64 covers a Raspberry Pi 4 or 5 with a 64-bit
OS. Other platforms build from source with `cargo install`.

### Which LLMs does it work with?

Claude through an Anthropic API key, the models on OpenCode Go or OpenRouter, or models available to your
GitHub Copilot, OpenAI ChatGPT, or SuperGrok / X Premium subscription, chosen in `mokuzu configure`.
Voice calls and voice message transcripts also need an OpenAI API key or a SuperGrok or X
Premium sign-in.

### Does it work outside Discord?

No. Mokuzu runs only as a Discord bot, in DMs, server channels, threads, and voice channels.

### Is it safe to run on my own machine?

Its own tools cannot change anything outside its workspace folder, hidden files such as `~/.ssh`
are refused, and code runs in a sandbox without network. MCP calls and settings changes need
your approval, or a reviewer model's in auto mode. See [Approval](#approval).

### Is it free?

Mokuzu is free and open source under MIT or Apache-2.0. You pay your model provider for what
it uses.

## Development

```sh
cargo test                    # unit tests
cargo test -- --ignored       # also the tests that call real services (npx, your model)
cargo clippy --all-targets -- -D warnings
```

To test an OAuth provider against its live service with a separate config, sign in using
that same config path and run the existing tool and follow-up conversation check:

```sh
cargo run -- --config /path/to/test-config.toml login github-copilot  # or chatgpt
MOKUZU_TEST_CONFIG=/path/to/test-config.toml cargo test -- --ignored tool_round_trip_on_the_real_model
```

Pushing a `v*` tag that matches the version in `crates/mokuzu/Cargo.toml` builds every platform
and publishes a GitHub release.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
