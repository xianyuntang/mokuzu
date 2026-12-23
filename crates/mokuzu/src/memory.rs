//! Long-term memory: short facts the agent saves itself about its owner, shared by every
//! conversation and loaded before every turn.

use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta, TimeZone as _, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};

use rig_core::completion::ToolDefinition;

use crate::db::{Hit, Memory};
use crate::search;

/// Total characters across all entries; everything here rides along in every request.
// ponytail: fixed budget; make it configurable if people hit it.
pub const CHAR_LIMIT: usize = 5_000;

/// Stable guidance for the system prompt; the entries themselves come from `snapshot`.
pub const GUIDANCE: &str = "\
# Memory
You have long-term memory about the user, shared by all of your conversations with them. It is \
reloaded before every message. \
Save with the memory tool facts that matter from now on: who you are talking to, their \
preferences, names or roles they give you, stable facts about this machine, standing conventions. \
When the user asks you to remember something, or tells you such a fact, call the memory tool in \
that same response. Never say you remembered or noted something unless the memory tool call \
succeeded; replying \"noted\" without the call saves nothing. \
Skip task progress, things that are easy to rediscover, and anything stale within a week. \
Write declarative facts (\"User prefers short answers\"), not instructions to yourself. \
When memory is full, replace or merge stale entries instead of skipping the save. \
When the user refers to something from before that you cannot see (an earlier chat, another \
thread, \"what I told you\"), call search_history before answering; never say you don't remember \
without searching.";

/// A change the memory tool asked for, already validated against the current entries.
#[derive(Debug, PartialEq, Eq)]
pub enum Edit {
    Add(String),
    Replace(i64, String),
    Remove(i64),
}

pub fn tool() -> ToolDefinition {
    crate::agent::define_tool(
        "memory",
        format!(
            "Add, replace, or remove a long-term memory entry about the user, shared by all of your \
         conversations with them. Entries \
         load before every message, so keep them short and high-signal. Total budget: {CHAR_LIMIT} characters."
        ),
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["add", "replace", "remove"]},
                "content": {
                    "type": "string",
                    "description": "The entry text, for add and replace. For replace this is the whole new entry.",
                },
                "old_text": {
                    "type": "string",
                    "description": "For replace and remove: a short substring that identifies exactly one existing entry.",
                },
            },
            "required": ["action"],
        }),
    )
}

/// Hits returned per history search, and characters kept of each.
pub const HISTORY_HITS: usize = 10;
const HIT_CHARS: usize = 500;

pub fn history_tool() -> ToolDefinition {
    crate::agent::define_tool(
        "search_history",
        "Search messages that are not in your context: earlier ones of this \
                  conversation that a summary replaced, and your other conversations with \
                  the user (other threads, DMs, voice calls, scheduled runs). Use it when the \
                  user refers to something from before that you cannot see. Finds messages \
                  containing every word of `query` (any language, ASCII case ignored), newest \
                  first, a page at a time. For something from a while ago, narrow it with `after` \
                  and `before` rather than paging through everything since. Dates and times are \
                  in the user's time zone. Covers what the user and you wrote, not tool output."
            .to_owned(),
        json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Words to look for, separated by spaces, e.g. `貓 名字`."},
                "after": {"type": "string", "description": "Only messages from this date on, YYYY-MM-DD."},
                "before": {"type": "string", "description": "Only messages from before this date, YYYY-MM-DD; the day itself is left out."},
                "page": {"type": "integer", "minimum": 1, "description": "Which page of matches, 1 (the default) being the newest."},
            },
            "required": ["query"],
        }),
    )
}

/// One search_history call, validated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    pub terms: Vec<String>,
    /// First moment to include, written like `messages.created_at` so the two compare as text.
    pub after: Option<String>,
    /// First moment to leave out.
    pub before: Option<String>,
    /// Pages of newer matches to skip.
    pub skip_pages: u32,
}

/// The search a search_history call asks for, its dates read in `zone`, or a problem for the model.
pub fn history_query(args: &Value, zone: Tz) -> Result<HistoryQuery, String> {
    let terms: Vec<String> = args["query"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if terms.is_empty() {
        return Err("`query` needs at least one word".to_owned());
    }
    let (after, before) = (search::date(args, "after")?, search::date(args, "before")?);
    if let (Some(after), Some(before)) = (after, before)
        && after >= before
    {
        return Err(format!(
            "`after` ({after}) must be earlier than `before` ({before}), whose own day is left out"
        ));
    }
    let page = match &args["page"] {
        Value::Null => 1,
        page => page
            .as_u64()
            .and_then(|page| u32::try_from(page).ok())
            .filter(|page| *page > 0)
            .ok_or("`page` must be a whole number from 1")?,
    };
    Ok(HistoryQuery {
        terms,
        after: after.map(|date| day_start(date, zone)).transpose()?,
        before: before.map(|date| day_start(date, zone)).transpose()?,
        skip_pages: page - 1,
    })
}

/// When `date` begins in `zone`, written like `messages.created_at`.
fn day_start(date: NaiveDate, zone: Tz) -> Result<String, String> {
    let midnight = date.and_time(NaiveTime::MIN);
    zone.from_local_datetime(&midnight)
        .earliest()
        // Some zones start daylight saving at midnight, so that day begins at 01:00.
        .or_else(|| {
            zone.from_local_datetime(&(midnight + TimeDelta::hours(1)))
                .earliest()
        })
        .map(|start| {
            start
                .with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        })
        .ok_or_else(|| format!("{date} does not exist in this time zone"))
}

/// One page of search hits as the model sees them, their times in `zone`; `more` says whether
/// older ones follow.
pub fn render_hits(hits: &[Hit], query: &HistoryQuery, more: bool, zone: Tz) -> String {
    if hits.is_empty() {
        return if query.skip_pages > 0 {
            "no more matches".to_owned()
        } else {
            "no earlier messages match".to_owned()
        };
    }
    let mut blocks: Vec<String> = hits
        .iter()
        .map(|hit| {
            let place = if hit.here {
                ""
            } else {
                ", another conversation"
            };
            let at = DateTime::parse_from_rfc3339(&hit.at).map_or_else(
                |_| hit.at.clone(),
                |at| at.with_timezone(&zone).format("%Y-%m-%d %H:%M").to_string(),
            );
            let mut line = format!("[{at} {}{place}] {}", hit.role, shorten(&hit.text));
            if let Some(reply) = &hit.reply {
                line.push_str(&format!("\n[reply] {}", shorten(reply)));
            }
            line
        })
        .collect();
    if more {
        blocks.push(format!(
            "(older matches follow: page {})",
            u64::from(query.skip_pages) + 2
        ));
    }
    blocks.join("\n\n")
}

/// `text` cut to `HIT_CHARS` characters.
fn shorten(text: &str) -> String {
    let mut short: String = text.chars().take(HIT_CHARS).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// The saved entries as they appear in the system prompt.
pub fn snapshot(entries: &[Memory]) -> String {
    if entries.is_empty() {
        return "Saved facts: none yet. You have not met this user here. Before anything else, \
                briefly introduce yourself and ask who they are and what to call them; hold off on \
                their request until they answer. When they do, save it with the memory tool, then \
                carry on with what they first asked."
            .to_owned();
    }
    let list: Vec<String> = entries.iter().map(|e| format!("- {}", e.content)).collect();
    format!("Saved facts:\n{}", list.join("\n"))
}

/// Validates a memory tool call against `entries`. Returns the edit and the characters used after it,
/// or a message for the model explaining what to fix.
pub fn plan(entries: &[Memory], args: &Value) -> Result<(Edit, usize), String> {
    let content = args["content"]
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let needs_content = || {
        content
            .map(str::to_owned)
            .ok_or("`content` is required for add and replace")
    };
    let edit = match args["action"].as_str().unwrap_or_default() {
        "add" => Edit::Add(needs_content()?),
        "replace" => Edit::Replace(target(entries, args)?, needs_content()?),
        "remove" => Edit::Remove(target(entries, args)?),
        other => {
            return Err(format!(
                "unknown action {other:?}; use add, replace, or remove"
            ));
        }
    };
    let (dropped, added) = match &edit {
        Edit::Add(text) => (None, text.chars().count()),
        Edit::Replace(id, text) => (Some(*id), text.chars().count()),
        Edit::Remove(id) => (Some(*id), 0),
    };
    let used = added
        + entries
            .iter()
            .filter(|e| Some(e.id) != dropped)
            .map(|e| e.content.chars().count())
            .sum::<usize>();
    if used > CHAR_LIMIT {
        return Err(format!(
            "memory is full: this would use {used}/{CHAR_LIMIT} characters. \
             Replace or remove stale entries first.\n{}",
            snapshot(entries)
        ));
    }
    Ok((edit, used))
}

/// The one entry whose text contains `old_text`.
fn target(entries: &[Memory], args: &Value) -> Result<i64, String> {
    let needle = args["old_text"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .ok_or("`old_text` is required for replace and remove")?;
    let found: Vec<&Memory> = entries
        .iter()
        .filter(|e| e.content.contains(needle))
        .collect();
    match found.as_slice() {
        [one] => Ok(one.id),
        [] => Err(format!(
            "no entry contains {needle:?}\n{}",
            snapshot(entries)
        )),
        many => Err(format!(
            "{needle:?} matches {} entries; use a longer substring",
            many.len()
        )),
    }
}

/// One line telling the user what the agent just remembered or forgot.
pub fn describe(edit: &Edit, entries: &[Memory]) -> String {
    let old = |id: &i64| {
        entries
            .iter()
            .find(|e| e.id == *id)
            .map_or("", |e| e.content.as_str())
            .to_owned()
    };
    match edit {
        Edit::Add(text) => format!("🧠 remembered: {text}"),
        Edit::Replace(_, text) => format!("🧠 updated memory: {text}"),
        Edit::Remove(id) => format!("🧠 forgot: {}", old(id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, content: &str) -> Memory {
        Memory {
            id,
            content: content.to_owned(),
        }
    }

    #[test]
    fn history_dates_are_the_users_days() {
        let taipei = chrono_tz::Asia::Taipei;
        let query = history_query(
            &json!({"query": "貓 名字", "after": "2026-10-01", "before": "2026-10-02", "page": 3}),
            taipei,
        );
        assert_eq!(
            query,
            Ok(HistoryQuery {
                terms: vec!["貓".to_owned(), "名字".to_owned()],
                after: Some("2026-09-30T16:00:00.000Z".to_owned()),
                before: Some("2026-10-01T16:00:00.000Z".to_owned()),
                skip_pages: 2,
            })
        );
        // Clocks in Cairo jumped from 00:00 to 01:00 on this day.
        assert_eq!(
            history_query(
                &json!({"query": "x", "after": "2026-04-24"}),
                chrono_tz::Africa::Cairo
            )
            .map(|q| q.after),
            Ok(Some("2026-04-23T22:00:00.000Z".to_owned()))
        );
        for bad in [
            json!({"query": " "}),
            json!({"query": "x", "after": "yesterday"}),
            json!({"query": "x", "after": "2026-10-02", "before": "2026-10-02"}),
            json!({"query": "x", "page": 0}),
            json!({"query": "x", "page": -1}),
            json!({"query": "x", "page": 1.5}),
        ] {
            assert!(history_query(&bad, taipei).is_err(), "{bad}");
        }
    }

    #[test]
    fn hits_show_local_times_and_the_next_page() {
        let hit = Hit {
            at: "2026-09-30T16:30:00.123Z".to_owned(),
            role: "user".to_owned(),
            text: "hi".to_owned(),
            here: true,
            reply: None,
        };
        let zone = chrono_tz::Asia::Taipei;
        let first = HistoryQuery::default();
        assert_eq!(
            render_hits(std::slice::from_ref(&hit), &first, true, zone),
            "[2026-10-01 00:30 user] hi\n\n(older matches follow: page 2)"
        );
        assert_eq!(
            render_hits(&[hit], &first, false, zone),
            "[2026-10-01 00:30 user] hi"
        );
        let second = HistoryQuery {
            skip_pages: 1,
            ..first
        };
        assert_eq!(render_hits(&[], &second, false, zone), "no more matches");
    }

    #[test]
    fn plan_validates_targets_and_budget() {
        let entries = [
            entry(1, "User is Alex"),
            entry(2, "Server runs Ubuntu 24.04"),
        ];
        let add = json!({"action": "add", "content": " Prefers zh-TW "});
        assert_eq!(
            plan(&entries, &add),
            Ok((Edit::Add("Prefers zh-TW".to_owned()), 12 + 24 + 13))
        );

        let replace =
            json!({"action": "replace", "old_text": "Ubuntu", "content": "Server runs Debian 13"});
        assert_eq!(
            plan(&entries, &replace).map(|(edit, _)| edit),
            Ok(Edit::Replace(2, "Server runs Debian 13".to_owned()))
        );
        let remove = json!({"action": "remove", "old_text": "Alex"});
        assert_eq!(plan(&entries, &remove), Ok((Edit::Remove(1), 24)));

        assert!(
            plan(&entries, &json!({"action": "remove", "old_text": "er"})).is_err(),
            "ambiguous"
        );
        assert!(plan(&entries, &json!({"action": "remove", "old_text": "nope"})).is_err());
        assert!(plan(&entries, &json!({"action": "add"})).is_err());

        let huge = json!({"action": "add", "content": "x".repeat(CHAR_LIMIT)});
        assert!(
            plan(&entries, &huge)
                .unwrap_err()
                .starts_with("memory is full")
        );
    }
}
