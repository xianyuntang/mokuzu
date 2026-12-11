//! `todo` tool: a step list the model writes before multi-step work and ticks off as it goes,
//! shown to the user as a live board. It lives for one turn.

use rig_core::completion::ToolDefinition;
use serde_json::{Value, json};

/// System prompt section.
pub const GUIDANCE: &str = "\
# Todo list
For a task of 3 or more steps, call todo before starting. List each distinct user request \
separately. For work you break down yourself, list steps you can complete and verify \
independently. Do not merge or split work to hit a target count. Work through the list in \
order and mark each step done as soon as you finish it. Add or drop steps as you learn more. \
Skip the list for quick questions and one-step tasks. Do not end your turn with open steps: \
finish them, or drop the ones no longer needed and say why.";

/// Steps per list; more means the task should be split differently.
const MAX_STEPS: usize = 30;
const MAX_STEP_CHARS: usize = 200;

pub fn tool() -> ToolDefinition {
    ToolDefinition {
        name: "todo".to_owned(),
        description: "Write your step list for the current task, replacing the previous one. Send \
                      every step each time, in order, with the ones finished marked done."
            .to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "step": {"type": "string", "description": "What to do, one short line."},
                            "done": {"type": "boolean"},
                        },
                        "required": ["step", "done"],
                    },
                },
            },
            "required": ["steps"],
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    text: String,
    done: bool,
}

/// The list in a todo call, or a problem for the model.
pub fn plan(args: &Value) -> Result<Vec<Step>, String> {
    let steps = args["steps"].as_array().ok_or("`steps` must be an array")?;
    if steps.len() > MAX_STEPS {
        return Err(format!(
            "at most {MAX_STEPS} steps; group small ones together"
        ));
    }
    steps
        .iter()
        .map(|step| {
            let text = step["step"].as_str().unwrap_or_default().trim();
            if text.is_empty() {
                return Err("every step needs a `step` text".to_owned());
            }
            if text.chars().count() > MAX_STEP_CHARS {
                return Err(format!("keep each step under {MAX_STEP_CHARS} characters"));
            }
            Ok(Step {
                text: text.to_owned(),
                done: step["done"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// The list as the user's board and the model's tool result, e.g. `📋 Todo 1/2` then a line per step.
pub fn render(steps: &[Step]) -> String {
    let done = steps.iter().filter(|step| step.done).count();
    let mut text = format!("📋 Todo {done}/{}", steps.len());
    for step in steps {
        // ○ is plain text in the theme's color; ⬜ is drawn as a big white tile in Discord.
        text.push_str(if step.done { "\n✅ " } else { "\n○ " });
        text.push_str(&step.text);
    }
    text
}

/// The steps not done yet, joined for a reminder; `None` when all are done.
pub fn open(steps: &[Step]) -> Option<String> {
    let open: Vec<&str> = steps
        .iter()
        .filter(|step| !step.done)
        .map(|step| step.text.as_str())
        .collect();
    (!open.is_empty()).then(|| open.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_renders_and_finds_open_steps() {
        let steps = plan(&json!({"steps": [
            {"step": " read config ", "done": true},
            {"step": "patch parser", "done": false},
            {"step": "run tests"},
        ]}))
        .expect("valid list");
        assert_eq!(
            render(&steps),
            "📋 Todo 1/3\n✅ read config\n○ patch parser\n○ run tests"
        );
        assert_eq!(open(&steps).as_deref(), Some("patch parser; run tests"));
        let finished = plan(&json!({"steps": [{"step": "a", "done": true}]})).expect("valid");
        assert_eq!(open(&finished), None);
    }

    #[test]
    fn rejects_bad_lists() {
        let long = "x".repeat(MAX_STEP_CHARS + 1);
        let many: Vec<Value> = (0..=MAX_STEPS).map(|_| json!({"step": "a"})).collect();
        for bad in [
            json!({}),
            json!({"steps": [{"step": "  "}]}),
            json!({"steps": [{"step": long}]}),
            json!({"steps": many}),
        ] {
            assert!(plan(&bad).is_err(), "{bad}");
        }
    }
}
