//! Conversation compaction: when history grows past a token budget, every turn but the most recent
//! `KEEP_TURNS` is replaced by a model-written summary with fixed sections, so requests stay within
//! the model's context window.

use std::collections::BTreeSet;

use rig_core::message::{
    AssistantContent, DocumentSourceKind, Message, ToolResult, ToolResultContent, UserContent,
};
use serde::Serialize;

/// Instructions for the summarizing request.
pub const SYSTEM: &str = "\
You compress conversation history so an assistant can continue it without the original. If the \
conversation begins with an earlier summary, merge it in: carry its content forward, updated by \
what happened since. Output exactly these seven sections, in this order, each a Markdown heading \
followed by concise bullet points; write `- none` under a section with nothing to say.

## Goal
What the user is trying to achieve overall.
## Constraints
Requirements, limits and stated preferences to respect.
## Decisions
Choices made, and why.
## Progress
What has been done: commands run and their important results, errors and how they were resolved.
## Next
Open tasks and next steps.
## Files
Files, paths and URLs touched or relevant, with what each is for.
## Context
Other facts about the machine and environment (versions, settings, accounts) needed to continue.

Keep the headings in English exactly as written; write the bullets in the conversation's language. \
Drop pleasantries and output that no longer matters. Stay under 1500 words. Output only the summary.";

/// Opens the replacement history; the summary is framed as context, not as a new request.
const SUMMARY_HEADER: &str = "[Summary of the earlier conversation, written when it was compacted]";
/// Most recent turns kept verbatim; everything older is summarized.
const KEEP_TURNS: usize = 2;
/// Turns each request sends whole: the current one and the one before, so a follow-up still sees
/// what the last reply was built from. Older turns go out trimmed (`trim_old`).
pub const FULL_TURNS: usize = 2;
/// Tool output characters kept per result in the transcript sent for summarizing.
const MAX_TOOL_OUTPUT_CHARS: usize = 2_000;

/// Rough cost of one image; providers bill by pixels, not by the size of its base64 data.
const IMAGE_TOKENS: usize = 1_500;

/// Rough token count: serialized characters / 3, between English (~4 per token) and CJK (~1-2),
/// with each image's data counted as `IMAGE_TOKENS` instead.
// ponytail: heuristic; switch to the provider's reported usage if the estimate misfires.
pub fn estimate_tokens(messages: &[Message]) -> usize {
    fn len(value: &impl Serialize) -> usize {
        serde_json::to_string(value).map_or(0, |s| s.chars().count())
    }
    messages
        .iter()
        .map(|m| {
            let chars = match m {
                // A block is stored beside the provider item it came from; a request sends one.
                Message::Assistant(turn) => turn
                    .content
                    .iter()
                    .map(|part| match part.native_item() {
                        Some(item) => len(item),
                        None => len(&part.canonical()),
                    })
                    .sum(),
                _ => len(m),
            };
            let images: Vec<usize> = match m {
                Message::User { content } => content
                    .iter()
                    .filter_map(|c| match c {
                        UserContent::Image(image) => match &image.data {
                            DocumentSourceKind::Base64(data) => Some(data.len()),
                            _ => Some(0),
                        },
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            chars.saturating_sub(images.iter().sum()) + images.len() * IMAGE_TOKENS * 3
        })
        .sum::<usize>()
        / 3
}

/// A user message that starts a turn, as opposed to one carrying tool results or a summary.
fn starts_turn(message: &Message) -> bool {
    matches!(message, Message::User { content } if content.iter().all(|c| match c {
        UserContent::ToolResult(_) => false,
        UserContent::Text(text) => !text.text().starts_with(SUMMARY_HEADER),
        _ => true,
    }))
}

/// Start of the last `keep` turns; 0 when no turn comes before them.
fn turns_start(messages: &[Message], keep: usize) -> usize {
    let starts: Vec<usize> = (0..messages.len())
        .filter(|&i| starts_turn(&messages[i]))
        .collect();
    match starts.len().checked_sub(keep) {
        Some(older) if older > 0 => starts[older],
        _ => 0,
    }
}

/// Where to split `messages` so the last `KEEP_TURNS` turns stay verbatim. Everything before the
/// returned index gets summarized; 0 when there is no older turn to summarize.
pub fn split_point(messages: &[Message]) -> usize {
    turns_start(messages, KEEP_TURNS)
}

/// Drops `message`'s reasoning; false when that leaves an assistant message empty, so it goes too.
pub fn drop_reasoning(message: &mut Message) -> bool {
    match message {
        Message::Assistant(turn) => {
            turn.content
                .retain(|part| !matches!(part, AssistantContent::Reasoning(_)));
            !turn.content.is_empty()
        }
        _ => true,
    }
}

/// Stands in for an image of an earlier turn; the reply that followed already says what it showed.
const IMAGE_GONE: &str = "[image from an earlier turn, no longer attached]";

/// `messages` as a request sends them: turns before the last `full_turns` lose their reasoning and
/// images and keep only the start and end of long tool output. Their replies already carry what
/// mattered, and the model can call the tool again for the rest. In the whole turns, a page
/// snapshot a later one from the same tool replaced is cut the same way: the page has moved on.
/// The stored history stays whole.
pub fn trim_old(messages: &[Message], full_turns: usize) -> Vec<Message> {
    let cut = turns_start(messages, full_turns);
    let mut trimmed = messages[..cut].to_vec();
    trimmed.retain_mut(drop_reasoning);
    for message in &mut trimmed {
        let Message::User { content } = message else {
            continue;
        };
        for part in content {
            match part {
                UserContent::ToolResult(result) => {
                    for item in &mut result.content {
                        if let ToolResultContent::Image(_) = item {
                            *item = ToolResultContent::text(IMAGE_GONE);
                        }
                    }
                    shorten_result(result);
                }
                UserContent::Image(_) => *part = UserContent::text(IMAGE_GONE),
                _ => {}
            }
        }
    }
    let mut recent = messages[cut..].to_vec();
    let mut later = BTreeSet::new();
    for message in recent.iter_mut().rev() {
        let Message::User { content } = message else {
            continue;
        };
        for part in content.iter_mut().rev() {
            if let UserContent::ToolResult(result) = part
                && result.name.ends_with("snapshot")
                && !later.insert(result.name.clone())
            {
                shorten_result(result);
            }
        }
    }
    trimmed.append(&mut recent);
    trimmed
}

/// Cuts each text of `result` to `MAX_TOOL_OUTPUT_CHARS`, keeping its start and end.
fn shorten_result(result: &mut ToolResult) {
    for item in &mut result.content {
        let ToolResultContent::Text(text) = item else {
            continue;
        };
        let total = text.text.chars().count();
        if total <= MAX_TOOL_OUTPUT_CHARS {
            continue;
        }
        let half = MAX_TOOL_OUTPUT_CHARS / 2;
        let head: String = text.text.chars().take(half).collect();
        let tail: String = text.text.chars().skip(total - half).collect();
        text.text = format!(
            "{head}\n[… {} characters of this earlier result cut; call the tool again if you need them …]\n{tail}",
            total - MAX_TOOL_OUTPUT_CHARS
        );
    }
}

/// Plain-text rendering of `messages` for the summarizer, with long tool output cut.
pub fn transcript(messages: &[Message]) -> String {
    let mut out = Vec::new();
    for message in messages {
        match message {
            Message::System { .. } => {}
            Message::User { content } => {
                for part in content {
                    match part {
                        UserContent::Text(text) => out.push(format!("User: {}", text.text())),
                        UserContent::ToolResult(result) => {
                            let text: String = result
                                .content
                                .iter()
                                .filter_map(ToolResultContent::as_text)
                                .collect::<Vec<_>>()
                                .join("\n");
                            let cut: String = text.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
                            let more = if cut.len() < text.len() { " […]" } else { "" };
                            out.push(format!("Tool result ({}): {cut}{more}", result.name));
                        }
                        UserContent::Image(_) => out.push("User: [image]".to_owned()),
                        _ => out.push("User: [attachment]".to_owned()),
                    }
                }
            }
            Message::Assistant(turn) => {
                for part in &turn.content {
                    match part {
                        AssistantContent::Text(text) => {
                            out.push(format!("Assistant: {}", text.text()));
                        }
                        AssistantContent::ToolCall(call) => out.push(format!(
                            "Assistant called {}: {}",
                            call.function.name,
                            call.function.raw_arguments()
                        )),
                        _ => {}
                    }
                }
            }
        }
    }
    out.join("\n\n")
}

/// The two messages that stand in for everything summarized.
pub fn summary_messages(summary: &str) -> [Message; 2] {
    [
        Message::user(format!("{SUMMARY_HEADER}\n\n{}", summary.trim())),
        Message::assistant("Understood. I'll continue from this summary."),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_counts_images_as_fixed_cost() {
        let image = |len| Message::User {
            content: vec![UserContent::Image(rig_core::message::Image {
                data: DocumentSourceKind::Base64("A".repeat(len)),
                ..Default::default()
            })],
        };
        let small = estimate_tokens(&[image(10)]);
        let big = estimate_tokens(&[image(3_000_000)]);
        assert_eq!(small, big);
        assert!((IMAGE_TOKENS..IMAGE_TOKENS + 100).contains(&big), "{big}");
    }

    #[test]
    fn estimate_counts_a_block_once() {
        let text = "x".repeat(3_000);
        let plain = AssistantContent::text(&text);
        let native = plain
            .clone()
            .with_native(serde_json::json!({"type": "text", "text": text}));
        assert_eq!(
            estimate_tokens(&[Message::from(plain)]),
            estimate_tokens(&[Message::from(native)])
        );
    }

    fn turn(prompt: &str, reply: &str) -> [Message; 2] {
        [Message::user(prompt), Message::assistant(reply)]
    }

    #[test]
    fn split_point_keeps_last_turns() {
        let mut messages = Vec::new();
        messages.extend(turn("old", "a"));
        messages.extend(turn("recent", "b"));
        assert_eq!(
            split_point(&messages),
            0,
            "nothing older than the kept turns"
        );
        messages.extend(turn("latest", "c"));
        assert_eq!(split_point(&messages), 2);
    }

    #[test]
    fn split_point_skips_summary_alone() {
        let mut messages = summary_messages("s").to_vec();
        messages.extend(turn("recent", "b"));
        messages.extend(turn("latest", "c"));
        assert_eq!(
            split_point(&messages),
            0,
            "re-summarizing the summary alone gains nothing"
        );
        messages.extend(turn("next", "d"));
        assert_eq!(split_point(&messages), 4);
    }

    #[test]
    fn trim_old_cuts_turns_before_the_full_ones() {
        let long = format!("start{}end", "字".repeat(MAX_TOOL_OUTPUT_CHARS * 3));
        let round = |prompt: &str, tool: &str| {
            let tool = rig_core::message::ToolName::new(tool).unwrap();
            let call = rig_core::message::ToolCall::from_wire(
                "c",
                rig_core::message::ToolFunction::new(tool, serde_json::json!({})),
            );
            vec![
                Message::User {
                    content: vec![
                        UserContent::text(prompt),
                        UserContent::Image(rig_core::message::Image::default()),
                    ],
                },
                Message::from(vec![
                    AssistantContent::reasoning("thinking"),
                    AssistantContent::ToolCall(call.clone()),
                ]),
                Message::from(call.result(vec![ToolResultContent::text(long.clone())])),
                Message::assistant("answer"),
            ]
        };
        let snapshot = "browser__browser_snapshot";
        let messages = [
            round("old", "fetch_url"),
            round("previous", snapshot),
            round("current", snapshot),
        ]
        .concat();
        let trimmed = trim_old(&messages, FULL_TURNS);
        let result = |m: &Message| match m {
            Message::User { content } => match &content[0] {
                UserContent::ToolResult(r) => r.content[0].as_text().map(str::to_owned),
                _ => None,
            },
            _ => None,
        };
        let is_cut = |text: String| {
            text.starts_with("start")
                && text.ends_with("end")
                && text.contains("call the tool again")
                && text.chars().count() < MAX_TOOL_OUTPUT_CHARS + 100
        };
        // The old turn lost its image, its reasoning and most of its tool output; its tool call
        // stays.
        assert!(matches!(&trimmed[0], Message::User { content }
                if matches!(&content[1], UserContent::Text(t) if t.text() == IMAGE_GONE)));
        assert!(matches!(&trimmed[1], Message::Assistant(turn)
                if matches!(turn.content[..], [AssistantContent::ToolCall(_)])));
        assert!(is_cut(result(&trimmed[2]).expect("old tool result")));
        // The whole turns go out as stored, except the snapshot the current turn's replaced.
        assert!(is_cut(result(&trimmed[6]).expect("replaced snapshot")));
        assert_eq!(result(&trimmed[10]), Some(long.clone()));
        assert_eq!(trimmed[4..6], messages[4..6]);
        assert_eq!(trimmed[7..], messages[7..]);
        assert_eq!(trim_old(&messages[..8], FULL_TURNS), messages[..8]);
    }

    #[test]
    fn transcript_names_speakers() {
        let text = transcript(&turn("hi", "hello"));
        assert_eq!(text, "User: hi\n\nAssistant: hello");
        let [summary, ack] = summary_messages(" s ");
        assert!(!starts_turn(&summary));
        assert!(matches!(ack, Message::Assistant(_)));
    }
}
