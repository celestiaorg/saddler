//! Instructions and Responses input rebuilt from the app's transcript every
//! turn.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path};

use base64::Engine as _;
use saddler_core::attach::MAX_CHAT_ATTACHMENT_BYTES;
use saddler_core::message::{
    BLOCK_IMAGE, BLOCK_TEXT, BLOCK_THINKING, BLOCK_TOOL_RESULT, BLOCK_TOOL_USE, ImagePayload,
    blank_input, late_tool_inputs,
};
use saddler_core::{Message, Role, StreamStatus, ToolImage, TurnRequest, UserImage};

use super::types::{
    InputContent, InputItem, assistant_text, function_call_item, function_output_item, user_text,
};

/// The serialized input is capped so a long chat cannot exceed request
/// limits; the oldest groups drop first.
pub const MAX_HISTORY_BYTES: usize = 8 << 20;

/// Codex's default AGENTS.md budget.
pub const MAX_REPO_RULES_BYTES: u64 = 32 << 10;

/// The environment and repo rules (when `environment`), then the system
/// prompts. The turn's context goes on the user message instead (see
/// [`harness_history`]), so the instructions, and the server's prompt cache,
/// hold across turns.
pub fn harness_instructions(req: &TurnRequest, environment: bool) -> String {
    let wt = if environment {
        req.cwd.to_string_lossy()
    } else {
        "".into()
    };
    join_system_parts(&[
        &harness_env(&wt),
        &repo_rules(&wt),
        &req.system_prompt,
        &req.append_system_prompt,
    ])
}

/// The working directory, platform and date block; empty without a cwd.
pub fn harness_env(cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let (os, arch) = go_platform();
    format!(
        "## Environment\nWorking directory: {cwd}\nPlatform: {os}/{arch}\nToday's date: {}",
        chrono::Local::now().format("%Y-%m-%d")
    )
}

/// This build's OS and arch as GOOS / GOARCH names (`darwin`, `amd64`).
pub fn go_platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    (os, arch)
}

/// The cwd's AGENTS.md (else CLAUDE.md), which Claude Code and Codex load on
/// their own. Regular files only: a symlinked AGENTS.md could point outside
/// the cwd and ship a secret to the provider.
pub fn repo_rules(cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let p = Path::new(cwd).join(name);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_file() => {}
            _ => continue,
        }
        let Ok(f) = std::fs::File::open(&p) else {
            continue;
        };
        let mut b = Vec::new();
        let _ = f.take(MAX_REPO_RULES_BYTES).read_to_end(&mut b);
        let body = String::from_utf8_lossy(&b);
        let body = body.trim();
        if !body.is_empty() {
            return format!("## Repo instructions ({name})\n{body}");
        }
    }
    String::new()
}

/// Non-blank trimmed parts joined by a blank line.
pub fn join_system_parts(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The Responses input for this turn: the transcript after
/// `history_after_id`, without unfinished rows or the current user row
/// (`user_message_id`), then the prompt. Stored images resolve under
/// `data_root`. The turn's context follows the prompt on the user message.
pub fn harness_history(
    msgs: &[Message],
    req: &TurnRequest,
    data_root: Option<&Path>,
) -> Vec<InputItem> {
    let mut start = 0;
    if !req.history_after_id.is_empty()
        && let Some(i) = msgs.iter().position(|m| m.id == req.history_after_id)
    {
        start = i + 1;
    }
    let mut out = Vec::new();
    let mut call_ids: HashMap<String, String> = HashMap::new();
    let late = late_tool_inputs(msgs);
    for m in &msgs[start..] {
        if !req.user_message_id.is_empty() && m.id == req.user_message_id {
            continue;
        }
        if matches!(
            m.stream_status,
            StreamStatus::Pending | StreamStatus::Streaming
        ) {
            continue;
        }
        out.extend(items_from_message(m, &mut call_ids, &late, data_root));
    }
    answer_open_calls(&mut out);
    out.push(user_item(&req.with_turn_context(&req.prompt), &req.images));
    cap_history(out)
}

/// Answers calls whose turn stopped first: the API rejects a call without an
/// output.
fn answer_open_calls(items: &mut Vec<InputItem>) {
    let answered: HashSet<String> = items
        .iter()
        .filter(|i| i.r#type == "function_call_output")
        .map(|i| i.call_id.clone())
        .collect();
    for i in (0..items.len()).rev() {
        if items[i].r#type == "function_call" && !answered.contains(&items[i].call_id) {
            let output = function_output_item(&items[i].call_id, "interrupted");
            items.insert(i + 1, output);
        }
    }
}

fn image_item(mime: &str, data: &str) -> InputContent {
    let mime = if mime.is_empty() { "image/png" } else { mime };
    InputContent {
        r#type: "input_image".into(),
        image_url: format!("data:{mime};base64,{data}"),
        ..Default::default()
    }
}

/// Opens the user message that carries tool images: neither API takes them in
/// the tool output everywhere.
const TOOL_IMAGES: &str = "Images returned by the tool calls above, in order:";

/// Tells the model, which would otherwise answer as if it saw them.
const IMAGES_DROPPED: &str = "<images from the tool calls above cannot be shown here>";

/// The user message after a round of tool outputs; `None` without images.
pub fn tool_images_item<'a>(images: impl IntoIterator<Item = &'a ToolImage>) -> Option<InputItem> {
    let mut item = user_text(TOOL_IMAGES);
    item.content
        .extend(images.into_iter().map(|i| image_item(&i.mime, &i.data)));
    (item.content.len() > 1).then_some(item)
}

/// Replaces tool images with a note, for a model that takes none. Whether
/// there were any.
pub fn drop_tool_images(input: &mut [InputItem]) -> bool {
    let mut dropped = false;
    for item in input {
        if item.content.len() > 1 && item.content[0].text == TOOL_IMAGES {
            *item = user_text(IMAGES_DROPPED);
            dropped = true;
        }
    }
    dropped
}

fn items_from_message(
    m: &Message,
    call_ids: &mut HashMap<String, String>,
    late: &HashMap<String, String>,
    data_root: Option<&Path>,
) -> Vec<InputItem> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut tool_images = Vec::new();
    let assistant = m.role == Role::Assistant;
    let flush = |text: &mut String, out: &mut Vec<InputItem>| {
        if text.is_empty() {
            return;
        }
        out.push(if assistant {
            assistant_text(text)
        } else {
            user_text(text)
        });
        text.clear();
    };
    for b in &m.content {
        match b.r#type.as_str() {
            BLOCK_TEXT => {
                let Some(p) = b.as_text() else { continue };
                if p.text.trim().is_empty() {
                    continue;
                }
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&p.text);
            }
            // Chain-of-thought is not replayed.
            BLOCK_THINKING => {}
            BLOCK_IMAGE => {
                flush(&mut text, &mut out);
                let Some(p) = b.as_image() else { continue };
                let Some(img) = user_image_from_stored(&p, data_root) else {
                    continue;
                };
                out.push(InputItem {
                    role: "user".into(),
                    content: vec![image_item(&img.mime, &img.data)],
                    ..Default::default()
                });
            }
            BLOCK_TOOL_USE => {
                flush(&mut text, &mut out);
                let Some(p) = b.as_tool_use() else { continue };
                let call_id = if p.provider_tool_use_id.is_empty() {
                    p.id.clone()
                } else {
                    p.provider_tool_use_id.clone()
                };
                call_ids.insert(p.id.clone(), call_id.clone());
                let input = late
                    .get(&p.id)
                    .filter(|_| blank_input(&p.input))
                    .unwrap_or(&p.input);
                out.push(function_call_item(&call_id, &p.name, input));
            }
            BLOCK_TOOL_RESULT => {
                flush(&mut text, &mut out);
                let Some(p) = b.as_tool_result() else {
                    continue;
                };
                let call_id = match call_ids.get(&p.tool_use_id) {
                    Some(c) if !c.is_empty() => c.clone(),
                    _ => p.tool_use_id.clone(),
                };
                out.push(function_output_item(&call_id, &p.result));
                tool_images.extend(p.images);
            }
            _ => {}
        }
    }
    flush(&mut text, &mut out);
    out.extend(tool_images_item(&tool_images));
    out
}

/// Reloads a persisted attachment so a replay sends the same bytes the
/// original turn used. The path must stay under `data_root`.
pub fn user_image_from_stored(p: &ImagePayload, data_root: Option<&Path>) -> Option<UserImage> {
    let rel = Path::new(&p.path);
    if p.id.is_empty()
        || p.path.is_empty()
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let raw = std::fs::read(data_root?.join(rel)).ok()?;
    if raw.is_empty() || raw.len() > MAX_CHAT_ATTACHMENT_BYTES {
        return None;
    }
    Some(UserImage {
        id: p.id.clone(),
        name: p.name.clone(),
        mime: p.mime.clone(),
        data: base64::engine::general_purpose::STANDARD.encode(raw),
        path: p.path.clone(),
    })
}

/// A user message: the text, then the images.
pub fn user_item(prompt: &str, images: &[UserImage]) -> InputItem {
    let mut item = InputItem {
        role: "user".into(),
        ..Default::default()
    };
    if !prompt.trim().is_empty() {
        item.content.push(InputContent {
            r#type: "input_text".into(),
            text: prompt.into(),
            ..Default::default()
        });
    }
    for img in images.iter().filter(|i| !i.data.is_empty()) {
        item.content.push(image_item(&img.mime, &img.data));
    }
    if item.content.is_empty() {
        item.content = vec![InputContent {
            r#type: "input_text".into(),
            text: prompt.into(),
            ..Default::default()
        }];
    }
    item
}

fn encoded_len(items: &[InputItem]) -> Option<usize> {
    serde_json::to_string(items).ok().map(|s| s.len())
}

/// Until the encoded input fits [`MAX_HISTORY_BYTES`], replaces tool images
/// with a note, then drops history groups, both oldest first; the current user
/// item always stays.
pub fn cap_history(input: Vec<InputItem>) -> Vec<InputItem> {
    let mut len = match encoded_len(&input) {
        Some(n) if n > MAX_HISTORY_BYTES => n,
        _ => return input,
    };
    if input.len() <= 1 {
        return input;
    }
    let mut head = input;
    for i in 0..head.len() - 1 {
        let item = &mut head[i..=i];
        let before = encoded_len(item).unwrap_or_default();
        if drop_tool_images(item) {
            len = len - before + encoded_len(item).unwrap_or_default();
            if len <= MAX_HISTORY_BYTES {
                return head;
            }
        }
    }
    let Some(keep) = head.pop() else {
        return head;
    };
    let mut start = 0;
    while start < head.len() {
        start += next_history_group(&head[start..]);
        let mut cand = head[start..].to_vec();
        cand.push(keep.clone());
        match encoded_len(&cand) {
            Some(n) if n > MAX_HISTORY_BYTES => {}
            _ => return cand,
        }
    }
    vec![keep]
}

/// How many leading items must drop together so a function_call is never
/// split from its output, a parallel call batch stays whole, and an
/// assistant turn keeps its calls.
pub fn next_history_group(input: &[InputItem]) -> usize {
    let Some(first) = input.first() else {
        return 0;
    };
    if first.r#type == "function_call_output" {
        return 1;
    }
    if first.r#type != "function_call" {
        let mut i = 1;
        while i < input.len()
            && (input[i].r#type == "function_call" || input[i].r#type == "function_call_output")
        {
            i += 1;
        }
        return i;
    }
    let mut need: HashSet<&str> = HashSet::from([first.call_id.as_str()]);
    let mut i = 1;
    while i < input.len() {
        let it = &input[i];
        match it.r#type.as_str() {
            "function_call" => {
                need.insert(&it.call_id);
                i += 1;
            }
            "function_call_output" => {
                if !need.remove(it.call_id.as_str()) {
                    return i;
                }
                i += 1;
                if need.is_empty() {
                    return i;
                }
            }
            _ => return i,
        }
    }
    i
}

#[cfg(test)]
mod tests;
