//! The history preamble: the stored transcript replayed as text in front of
//! the prompt, so a provider session that never saw the conversation (after a
//! provider switch, a fork or a rewind) continues from it.

use saddler_core::event::COMPACT_DONE;
use saddler_core::message::CompactPayload;
use saddler_core::{ContentBlock, Message, Role};

use crate::transcript::{TranscriptOptions, transcript_xml};

/// The first line of every preamble. A prompt that starts with it already
/// carries one and is not wrapped again.
pub const PREAMBLE_LEAD: &str = "This chat was forked from an earlier conversation.";

/// The preamble for `msgs`: every block but thinking (tool calls and results
/// survive), tool bodies clipped, prior preamble rows dropped, cut to the last
/// compaction watermark. Relative image paths resolve under `image_root`.
/// Empty when nothing renders.
pub fn history_preamble(msgs: &[Message], image_root: &str) -> String {
    let body = transcript_xml(
        &replay_messages(msgs),
        &TranscriptOptions {
            omit_thinking: true,
            clip_tools: true,
            image_root: image_root.to_owned(),
            ..TranscriptOptions::default()
        },
    );
    if body.is_empty() {
        return String::new();
    }
    format!(
        "{PREAMBLE_LEAD} Continue from the <transcript> below. Do not re-greet; pick up where it left off.\n\n{body}\n"
    )
}

/// Drops prior preamble rows, then cuts to the last finished compaction with
/// a summary, so the replay is summary + live tail.
pub fn replay_messages(msgs: &[Message]) -> Vec<Message> {
    let msgs: Vec<Message> = msgs.iter().filter(|m| !has_preamble(m)).cloned().collect();
    let mut cut: Option<(usize, usize)> = None;
    for (i, m) in msgs.iter().enumerate() {
        for (j, b) in m.content.iter().enumerate() {
            if done_summary(b).is_some() {
                cut = Some((i, j));
            }
        }
    }
    let Some((cut_msg, cut_block)) = cut else {
        return msgs;
    };
    let mut head = msgs[cut_msg].clone();
    head.content.drain(..cut_block);
    let mut out = Vec::with_capacity(msgs.len() - cut_msg);
    out.push(head);
    out.extend_from_slice(&msgs[cut_msg + 1..]);
    out
}

/// A user row whose text carried a preamble (an app that stored the wire).
pub fn has_preamble(m: &Message) -> bool {
    m.role == Role::User
        && m.content
            .iter()
            .filter_map(ContentBlock::as_text)
            .any(|p| p.text.contains(PREAMBLE_LEAD))
}

fn done_summary(b: &ContentBlock) -> Option<CompactPayload> {
    b.as_compact()
        .filter(|p| p.status == COMPACT_DONE && !p.summary.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_msg(id: &str, role: Role, text: &str) -> Message {
        blocks_msg(id, role, vec![ContentBlock::text(text)])
    }

    fn blocks_msg(id: &str, role: Role, content: Vec<ContentBlock>) -> Message {
        Message {
            id: id.into(),
            role,
            content,
            ..Message::default()
        }
    }

    #[test]
    fn golden() {
        let got = history_preamble(
            &[
                text_msg("", Role::User, "hello"),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![
                        ContentBlock::thinking("look at the tree", "", 0),
                        ContentBlock::tool_use("t1", "", "Bash", r#"{"command":"ls"}"#),
                    ],
                ),
                blocks_msg(
                    "",
                    Role::User,
                    vec![ContentBlock::tool_result("t1", "a.txt", false)],
                ),
                text_msg("", Role::Assistant, "hi back"),
            ],
            "",
        );
        let want = r#"This chat was forked from an earlier conversation. Continue from the <transcript> below. Do not re-greet; pick up where it left off.

<transcript>
<message role="user">
<text>hello</text>
</message>
<message role="assistant">
<tool_use name="Bash">
<input><![CDATA[{"command":"ls"}]]></input>
<result><![CDATA[a.txt]]></result>
</tool_use>
<text>hi back</text>
</message>
</transcript>

"#;
        assert_eq!(got, want);
        assert_eq!(history_preamble(&[], ""), "");
    }

    #[test]
    fn the_preamble_keeps_tool_results_and_drops_thinking() {
        let got = history_preamble(
            &[
                text_msg("", Role::User, "hello"),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![
                        ContentBlock::thinking("look at the tree", "", 0),
                        ContentBlock::tool_use("t1", "", "Bash", r#"{"command":"ls"}"#),
                    ],
                ),
                blocks_msg(
                    "",
                    Role::User,
                    vec![ContentBlock::tool_result("t1", "huge diff", false)],
                ),
                text_msg("", Role::Assistant, "hi back"),
            ],
            "",
        );
        assert!(got.contains("<transcript>") && got.contains("hello") && got.contains("hi back"));
        assert!(got.contains(r#"<tool_use name="Bash">"#));
        assert!(
            got.contains("<result><![CDATA[huge diff]]></result>"),
            "{got}"
        );
        for leak in [
            "id=",
            "tool_use_id=",
            "<tool_result",
            "<thinking",
            "look at the tree",
        ] {
            assert!(!got.contains(leak), "{leak}: {got}");
        }
    }

    #[test]
    fn the_preamble_cuts_to_the_last_compact_summary() {
        let got = history_preamble(
            &[
                text_msg("", Role::User, "ancient prompt"),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![ContentBlock::tool_use(
                        "t0",
                        "",
                        "Read",
                        r#"{"path":"roles.go"}"#,
                    )],
                ),
                blocks_msg(
                    "",
                    Role::User,
                    vec![ContentBlock::tool_result(
                        "t0",
                        &"old file ".repeat(200),
                        false,
                    )],
                ),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![
                        ContentBlock::text("done with the old file"),
                        ContentBlock::compact(
                            COMPACT_DONE,
                            "auto",
                            "older turns folded into a short brief",
                            800_000,
                        ),
                    ],
                ),
                text_msg("", Role::User, "keep going"),
                text_msg("", Role::Assistant, "post-compact reply"),
            ],
            "",
        );
        assert!(got.contains("older turns folded into a short brief"));
        assert!(got.contains("keep going") && got.contains("post-compact reply"));
        for old in ["ancient prompt", "old file", "done with the old file"] {
            assert!(!got.contains(old), "{old}");
        }
    }

    #[test]
    fn the_preamble_keeps_the_tail_when_a_later_compact_has_no_summary() {
        let got = history_preamble(
            &[
                text_msg("msg-old", Role::User, "ancient prompt"),
                blocks_msg(
                    "msg-compact",
                    Role::Assistant,
                    vec![
                        ContentBlock::compact(COMPACT_DONE, "auto", "first fold", 100_000),
                        ContentBlock::text("still live after empty second compact"),
                        ContentBlock::compact(COMPACT_DONE, "auto", "", 200_000),
                    ],
                ),
                text_msg("msg-live", Role::User, "keep going"),
            ],
            "",
        );
        assert!(got.contains("first fold"));
        assert!(
            got.contains("still live after empty second compact") && got.contains("keep going")
        );
        assert!(!got.contains("ancient prompt"));
    }

    #[test]
    fn the_preamble_keeps_history_when_a_compact_has_no_summary() {
        let got = history_preamble(
            &[
                text_msg("", Role::User, "please read roles.go"),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![
                        ContentBlock::compact(COMPACT_DONE, "auto", "", 167_219),
                        ContentBlock::text("ok"),
                    ],
                ),
            ],
            "",
        );
        assert!(got.contains("please read roles.go"));
    }

    #[test]
    fn the_preamble_clips_huge_tool_results() {
        let huge = "z".repeat(20 << 10);
        let got = history_preamble(
            &[
                text_msg("", Role::User, "please read the file"),
                blocks_msg(
                    "",
                    Role::Assistant,
                    vec![ContentBlock::tool_use(
                        "t1",
                        "",
                        "Read",
                        r#"{"path":"big.go"}"#,
                    )],
                ),
                blocks_msg(
                    "",
                    Role::User,
                    vec![ContentBlock::tool_result("t1", &huge, false)],
                ),
                text_msg("", Role::Assistant, "done reading"),
            ],
            "",
        );
        assert!(got.contains("please read the file") && got.contains("done reading"));
        assert!(!got.contains(&huge));
        assert!(got.contains("…(truncated)…"));
    }

    #[test]
    fn prior_preamble_rows_are_dropped() {
        let wire = history_preamble(&[text_msg("", Role::User, "first")], "") + "second";
        let got = history_preamble(
            &[
                text_msg("", Role::User, "first"),
                text_msg("", Role::User, &wire),
                text_msg("", Role::Assistant, "reply"),
            ],
            "",
        );
        assert_eq!(got.matches(PREAMBLE_LEAD).count(), 1, "{got}");
        assert!(got.contains("reply"));
    }

    #[test]
    fn images_resolve_under_the_root() {
        let got = history_preamble(
            &[blocks_msg(
                "",
                Role::User,
                vec![
                    ContentBlock::text("what's wrong here"),
                    ContentBlock::image("img-1", "shot.png", "image/png", "att/img-1.png"),
                ],
            )],
            "/data",
        );
        assert!(
            got.contains(r#"<image name="shot.png" mime="image/png" path="/data/att/img-1.png"/>"#),
            "{got}"
        );
    }
}
