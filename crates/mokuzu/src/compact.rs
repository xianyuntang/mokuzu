//! Conversation compaction: when history grows past a token budget, every turn but the most recent
//! `KEEP_TURNS` is replaced by a model-written summary with fixed sections, so requests stay within
//! the model's context window.

use rig_core::message::{
    AssistantContent, DocumentSourceKind, Message, ToolResultContent, UserContent,
};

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
/// Tool output characters kept per result in the transcript sent for summarizing.
const MAX_TOOL_OUTPUT_CHARS: usize = 2_000;

/// Rough cost of one image; providers bill by pixels, not by the size of its base64 data.
const IMAGE_TOKENS: usize = 1_500;

/// Rough token count: serialized characters / 3, between English (~4 per token) and CJK (~1-2),
/// with each image's data counted as `IMAGE_TOKENS` instead.
// ponytail: heuristic; switch to the provider's reported usage if the estimate misfires.
pub fn estimate_tokens(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|m| {
            let chars = serde_json::to_string(m).map_or(0, |s| s.chars().count());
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

/// Where to split `messages` so the last `KEEP_TURNS` turns stay verbatim. Everything before the
/// returned index gets summarized; 0 when there is no older turn to summarize.
pub fn split_point(messages: &[Message]) -> usize {
    let starts: Vec<usize> = (0..messages.len())
        .filter(|&i| starts_turn(&messages[i]))
        .collect();
    match starts.len().checked_sub(KEEP_TURNS) {
        Some(older) if older > 0 => starts[older],
        _ => 0,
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
            Message::Assistant { content, .. } => {
                for part in content {
                    match part {
                        AssistantContent::Text(text) => {
                            out.push(format!("Assistant: {}", text.text()));
                        }
                        AssistantContent::ToolCall(call) => out.push(format!(
                            "Assistant called {}: {}",
                            call.function.name, call.function.arguments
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
    fn transcript_names_speakers() {
        let text = transcript(&turn("hi", "hello"));
        assert_eq!(text, "User: hi\n\nAssistant: hello");
        let [summary, ack] = summary_messages(" s ");
        assert!(!starts_turn(&summary));
        assert!(matches!(ack, Message::Assistant { .. }));
    }
}
