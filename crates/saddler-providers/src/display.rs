//! One-line summaries of raw provider tool calls for activity feeds and
//! `ToolStep::summary`, shared by every harness.

use saddler_core::Provider;
use serde_json::{Map, Value};

/// Feed summaries stay readable when expanded; collapsed rows clip in the UI.
pub(crate) const FEED_INPUT_LIMIT: usize = 8000;

/// The feed summary of a raw provider tool call, via the provider's common
/// vocabulary so wording matches across providers.
pub fn summarize_display_input(provider: &dyn Provider, name: &str, input: &str) -> String {
    let d = provider.display_tool(name, input);
    summarize_tool_input(&d.name, &d.input)
}

/// Cursor and Codex tool names in the common vocabulary; unknown names pass
/// through, so a tool added after this build renders with its raw name.
#[cfg_attr(not(any(feature = "codex", feature = "cursor")), allow(dead_code))]
pub(crate) fn canonical_tool(name: &str) -> &str {
    match name {
        "shell" => "Bash",
        "read" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "glob" => "Glob",
        "grep" => "Grep",
        "delete" => "Delete",
        "updateTodos" => "TodoWrite",
        "task" => "Task",
        "createPlan" => "CreatePlan",
        _ => name,
    }
}

/// The plan markdown of a Cursor `createPlan` input; empty when missing,
/// malformed, or not yet filled in (Cursor streams a first `{"plan":""}`
/// frame).
#[cfg_attr(not(feature = "cursor"), allow(dead_code))]
pub(crate) fn create_plan_body(raw: &str) -> String {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.get("plan")?.as_str().map(|p| p.trim().to_owned()))
        .unwrap_or_default()
}

/// Claude Code renamed `Task` to `Agent` in v2.1.63; the common vocabulary
/// keeps `Task`.
#[cfg_attr(not(any(feature = "claude", feature = "compatible")), allow(dead_code))]
pub(crate) fn canonical_claude_tool(name: &str) -> &str {
    match name {
        "Agent" => "Task",
        _ => name,
    }
}

/// Claude Code's background-Task ack. Anchored to the ack prefix so a file
/// that merely mentions the phrase is not taken for one.
#[cfg_attr(not(feature = "claude"), allow(dead_code))]
pub(crate) fn is_subagent_launch_meta(s: &str) -> bool {
    s.trim().starts_with("Async agent launched successfully")
}

/// At most `n` bytes plus an ellipsis, cut on a rune start at or before byte
/// `n - 1`.
pub(crate) fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_owned();
    }
    let mut cut = n.saturating_sub(1);
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

/// A plan update as "2/5 · <the in-progress item>".
fn summarize_todos(m: &Map<String, Value>) -> String {
    let Some(Value::Array(items)) = m.get("todos") else {
        return String::new();
    };
    if items.is_empty() {
        return String::new();
    }
    let mut done = 0;
    let mut active = "";
    for it in items {
        let status = it.get("status");
        if status == Some(&Value::String("completed".into())) {
            done += 1;
        } else if status == Some(&Value::String("in_progress".into()))
            && let Some(Value::String(s)) = it.get("content")
            && active.is_empty()
        {
            active = s;
        }
    }
    let head = format!("{done}/{}", items.len());
    if !active.is_empty() {
        return truncate(&format!("{head} · {active}"), FEED_INPUT_LIMIT);
    }
    head
}

/// A human-readable tool input for the activity feed and step stream: the
/// salient field per tool (file_path, command, summary) instead of raw JSON.
pub fn summarize_tool_input(tool: &str, raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let fallback = || truncate(raw.trim(), FEED_INPUT_LIMIT);
    let empty = Map::new();
    let parsed = serde_json::from_str::<Value>(raw);
    let input = match &parsed {
        Ok(Value::Object(m)) => m,
        Ok(Value::Null) => &empty,
        _ => return fallback(),
    };
    let s = |k: &str| match input.get(k) {
        Some(Value::String(v)) => v.as_str(),
        _ => "",
    };
    let parts = |a: &str, b: &str, extra: &str| {
        let mut parts = Vec::with_capacity(2);
        match (a.is_empty(), b.is_empty()) {
            (false, false) => parts.push(format!("{a} → {b}")),
            (false, true) => parts.push(a.to_owned()),
            (true, false) => parts.push(b.to_owned()),
            (true, true) => {}
        }
        if !extra.is_empty() {
            parts.push(extra.to_owned());
        }
        parts
    };
    match tool {
        "Read" | "Edit" | "Write" | "Delete" if !s("file_path").is_empty() => {
            return s("file_path").to_owned();
        }
        "Bash" if !s("command").is_empty() => return truncate(s("command"), FEED_INPUT_LIMIT),
        "Glob" => {
            for k in ["pattern", "glob_pattern"] {
                if !s(k).is_empty() {
                    return s(k).to_owned();
                }
            }
        }
        "Grep" => {
            let p = s("pattern");
            if !p.is_empty() {
                let path = s("path");
                if !path.is_empty() {
                    return format!("{:?} in {path}", p);
                }
                return format!("{p:?}");
            }
        }
        "WebFetch" if !s("url").is_empty() => return truncate(s("url"), FEED_INPUT_LIMIT),
        "WebSearch" => {
            for k in ["query", "search_term"] {
                if !s(k).is_empty() {
                    return truncate(s(k), FEED_INPUT_LIMIT);
                }
            }
        }
        "ToolSearch" if !s("query").is_empty() => return s("query").to_owned(),
        "TodoWrite" => return summarize_todos(input),
        "CreatePlan" if !s("plan").is_empty() => {
            return truncate(first_line_of(s("plan")).trim(), FEED_INPUT_LIMIT);
        }
        "Skill" => {
            let sk = s("skill");
            if !sk.is_empty() {
                let a = s("args");
                if !a.is_empty() {
                    return format!("{sk} {}", truncate(a, 120));
                }
                return sk.to_owned();
            }
        }
        "Task" => {
            if !s("subagent_type").is_empty() {
                return s("subagent_type").to_owned();
            }
            if !s("prompt").is_empty() {
                return truncate(s("prompt"), 120);
            }
        }
        "SendMessage" => {
            for k in ["description", "summary"] {
                if !s(k).is_empty() {
                    return truncate(s(k), FEED_INPUT_LIMIT);
                }
            }
            for k in ["prompt", "message"] {
                if !s(k).is_empty() {
                    return truncate(s(k), 120);
                }
            }
        }
        "TaskCreate" if !s("subject").is_empty() => {
            return truncate(s("subject"), FEED_INPUT_LIMIT);
        }
        "TaskUpdate" => {
            let mut id = s("taskId");
            if id.is_empty() {
                id = s("task_id");
            }
            let id = if id.is_empty() {
                String::new()
            } else {
                format!("#{}", id.strip_prefix('#').unwrap_or(id))
            };
            let p = parts(&id, s("status"), s("subject"));
            if !p.is_empty() {
                return truncate(&p.join(" · "), FEED_INPUT_LIMIT);
            }
        }
        "TaskGet" => {
            let mut id = s("taskId");
            if id.is_empty() {
                id = s("task_id");
            }
            if !id.is_empty() {
                return format!("#{}", id.strip_prefix('#').unwrap_or(id));
            }
        }
        "TaskList" => return String::new(),
        "TaskStop" | "KillShell" => {
            for k in ["task_id", "shell_id"] {
                if !s(k).is_empty() {
                    return s(k).to_owned();
                }
            }
        }
        _ => {}
    }
    if tool.starts_with("mcp__") && !s("summary").is_empty() {
        return truncate(s("summary"), FEED_INPUT_LIMIT);
    }
    fallback()
}

fn first_line_of(s: &str) -> &str {
    s.split('\n').next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_is_rune_safe() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello", 4), "hel…");
        assert_eq!(truncate("a—b", 3), "a…");
        assert_eq!(truncate("ab", 0), "…");
    }

    #[test]
    fn summaries_pull_the_salient_field() {
        for (tool, input, want) in [
            (
                "Edit",
                r#"{"file_path":"src/app.go","old_string":"a"}"#,
                "src/app.go",
            ),
            ("Bash", r#"{"command":"go test ./..."}"#, "go test ./..."),
            ("Glob", r#"{"glob_pattern":"*.rs"}"#, "*.rs"),
            (
                "Grep",
                r#"{"pattern":"PRDetail","path":"src"}"#,
                r#""PRDetail" in src"#,
            ),
            ("WebSearch", r#"{"search_term":"q"}"#, "q"),
            ("Skill", r#"{"skill":"pdf","args":"x"}"#, "pdf x"),
            (
                "Task",
                r#"{"description":"d","subagent_type":"Explore","prompt":"p"}"#,
                "Explore",
            ),
            (
                "TaskUpdate",
                r##"{"taskId":"#3","status":"completed","subject":"S"}"##,
                "#3 → completed · S",
            ),
            ("TaskList", "{}", ""),
            (
                "CreatePlan",
                r#"{"plan":"  First line\nsecond"}"#,
                "First line",
            ),
            (
                "TodoWrite",
                r#"{"todos":[{"content":"a","status":"completed"},{"content":"b","status":"in_progress"},{"content":"c","status":"pending"}]}"#,
                "1/3 · b",
            ),
            (
                "mcp__app__done",
                r#"{"summary":"Created a game"}"#,
                "Created a game",
            ),
            ("mcp__app__x", r#"{"other":1}"#, r#"{"other":1}"#),
            ("Unknown", r#"  {"a":1}  "#, r#"{"a":1}"#),
            ("Read", "not json", "not json"),
            ("Read", "", ""),
        ] {
            assert_eq!(summarize_tool_input(tool, input), want, "{tool} {input}");
        }
    }
}
