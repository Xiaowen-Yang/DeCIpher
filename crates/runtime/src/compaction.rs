//! Token-aware context compaction.
//!
//! Compacts middle turns once prompt tokens reach 75% of the context window,
//! preserving `messages[0]`, atomic `ToolUse`/`ToolResult` turns, and strict role alternation.

use decipher_providers::types::{ContentBlock, Message, MessageContent};

/// Returns true if the current prompt token count warrants compaction.
///
/// Threshold: 75% of the model context window.
/// `prompt_tokens` is the actual token count from the last API response.
pub fn should_compact(prompt_tokens: u32, context_window: u32) -> bool {
    if context_window == 0 || prompt_tokens == 0 {
        return false;
    }
    prompt_tokens as f64 / context_window as f64 >= 0.75
}

/// Returns true if `msg` is an assistant message containing at least one `ToolUse` block.
fn has_tool_use(msg: &Message) -> bool {
    msg.role == "assistant"
        && matches!(
            &msg.content,
            MessageContent::Blocks(blocks)
                if blocks.iter().any(|b| matches!(b, ContentBlock::ToolUse { .. }))
        )
}

/// Returns true if `msg` is a user message containing at least one `ToolResult` block.
fn has_tool_result(msg: &Message) -> bool {
    msg.role == "user"
        && matches!(
            &msg.content,
            MessageContent::Blocks(blocks)
                if blocks.iter().any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        )
}

/// Partition `messages[1..]` into atomic `[start, end)` ranges,
/// grouping each `assistant(ToolUse)` with its following `user(ToolResult)` messages.
fn atomic_groups(messages: &[Message]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut i = 1;
    while i < messages.len() {
        let start = i;
        if has_tool_use(&messages[i]) {
            i += 1;
            while i < messages.len() && has_tool_result(&messages[i]) {
                i += 1;
            }
        } else {
            i += 1;
        }
        groups.push((start, i));
    }
    groups
}

/// Return a safe split index `split` separating compacted turns (`1..split`) from
/// kept recent turns (`split..`), keeping `messages[0]` and never splitting a
/// `ToolUse`/`ToolResult` group. Adjusts left to group start (or right to group end
/// if left lands at `1` and tail remains).
pub fn find_safe_split_index(messages: &[Message], keep_recent: usize) -> usize {
    let len = messages.len();
    if len <= 1 {
        return len;
    }

    let raw_split = len.saturating_sub(keep_recent);
    if raw_split <= 1 {
        return 1;
    }
    if raw_split >= len {
        return len;
    }

    for (start, end) in atomic_groups(messages) {
        if raw_split == start {
            return start;
        }
        if raw_split > start && raw_split < end {
            if start > 1 {
                return start;
            } else if end < len {
                return end;
            } else {
                return 1;
            }
        }
    }

    len
}

/// Merge `right` content into `left` when two adjacent messages share the same role.
fn merge_content(left: &mut MessageContent, right: MessageContent) {
    match (left, right) {
        (MessageContent::Text(a), MessageContent::Text(b)) => {
            if a.is_empty() {
                *a = b;
            } else if !b.is_empty() {
                a.push_str("\n\n");
                a.push_str(&b);
            }
        }
        (MessageContent::Blocks(a), MessageContent::Blocks(b)) => {
            a.extend(b);
        }
        (MessageContent::Blocks(a), MessageContent::Text(b)) => {
            if !b.is_empty() {
                a.push(ContentBlock::Text { text: b });
            }
        }
        (left_slot @ MessageContent::Text(_), MessageContent::Blocks(b)) => {
            let prev = match std::mem::replace(left_slot, MessageContent::Blocks(Vec::new())) {
                MessageContent::Text(t) => t,
                _ => unreachable!(),
            };
            let mut blocks = Vec::with_capacity(b.len() + usize::from(!prev.is_empty()));
            if !prev.is_empty() {
                blocks.push(ContentBlock::Text { text: prev });
            }
            blocks.extend(b);
            *left_slot = MessageContent::Blocks(blocks);
        }
    }
}

/// Merge adjacent messages that share the same role.
fn merge_consecutive_same_role(messages: Vec<Message>) -> Vec<Message> {
    let mut merged: Vec<Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        if let Some(last) = merged.last_mut() {
            if last.role == msg.role {
                merge_content(&mut last.content, msg.content);
                continue;
            }
        }
        merged.push(msg);
    }
    merged
}

/// Compact middle turns (`1..split`) into a summary placeholder while preserving
/// `messages[0]`, the recent tail (`split..`), and role alternation.
pub fn compact_messages(messages: &[Message], keep_recent: usize) -> Vec<Message> {
    if messages.len() <= keep_recent + 2 {
        return messages.to_vec();
    }

    let split = find_safe_split_index(messages, keep_recent);
    if split <= 1 {
        return messages.to_vec();
    }

    let removed = split - 1;
    let summary = Message {
        role: "user".to_string(),
        content: MessageContent::Text(format!(
            "[Earlier turns compacted — {removed} messages summarized]"
        )),
    };

    let mut raw = Vec::with_capacity(2 + messages.len() - split);
    raw.push(messages[0].clone());
    raw.push(summary);
    raw.extend_from_slice(&messages[split..]);

    merge_consecutive_same_role(raw)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use decipher_providers::types::{ContentBlock, Message, MessageContent};

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.to_string(),
            content: MessageContent::Text(text.to_string()),
        }
    }

    fn asst_tool_use(ids: &[&str], text: Option<&str>) -> Message {
        let mut blocks = Vec::new();
        if let Some(t) = text {
            blocks.push(ContentBlock::Text {
                text: t.to_string(),
            });
        }
        for id in ids {
            blocks.push(ContentBlock::ToolUse {
                id: (*id).to_string(),
                name: "read_file".to_string(),
                input: serde_json::json!({"path": format!("{id}.txt")}),
            });
        }
        Message {
            role: "assistant".to_string(),
            content: MessageContent::Blocks(blocks),
        }
    }

    fn user_tool_results(ids: &[&str]) -> Message {
        let blocks = ids
            .iter()
            .map(|id| ContentBlock::ToolResult {
                tool_use_id: (*id).to_string(),
                content: format!("result for {id}"),
                is_error: false,
            })
            .collect();
        Message {
            role: "user".to_string(),
            content: MessageContent::Blocks(blocks),
        }
    }

    fn extract_tool_use_ids(msg: &Message) -> HashSet<String> {
        match &msg.content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            MessageContent::Text(_) => HashSet::new(),
        }
    }

    fn extract_tool_result_ids(msg: &Message) -> HashSet<String> {
        match &msg.content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .collect(),
            MessageContent::Text(_) => HashSet::new(),
        }
    }

    /// Assert that a message sequence satisfies strict Anthropic & OpenAI API invariants:
    /// 1. No consecutive messages share the same role.
    /// 2. Every `assistant(ToolUse)` is immediately followed by a `user` message containing
    ///    all matching `ToolResult` IDs.
    /// 3. Every `user(ToolResult)` is immediately preceded by an `assistant` message
    ///    containing all matching `ToolUse` IDs.
    fn assert_valid_message_sequence(messages: &[Message]) {
        for pair in messages.windows(2) {
            assert_ne!(
                pair[0].role, pair[1].role,
                "illegal consecutive same-role messages: {:?}",
                pair.iter().map(|m| &m.role).collect::<Vec<_>>()
            );
        }

        for (i, m) in messages.iter().enumerate() {
            let use_ids = extract_tool_use_ids(m);
            if !use_ids.is_empty() {
                assert_eq!(m.role, "assistant", "ToolUse must belong to assistant");
                let next = messages
                    .get(i + 1)
                    .expect("dangling ToolUse at end of message sequence");
                assert_eq!(next.role, "user", "ToolUse must be followed by user ToolResult");
                let res_ids = extract_tool_result_ids(next);
                assert_eq!(
                    use_ids, res_ids,
                    "ToolUse IDs at index {i} do not match ToolResult IDs at index {}",
                    i + 1
                );
            }

            let res_ids = extract_tool_result_ids(m);
            if !res_ids.is_empty() {
                assert_eq!(m.role, "user", "ToolResult must belong to user");
                assert!(i > 0, "orphaned ToolResult at index 0");
                let prev = &messages[i - 1];
                assert_eq!(
                    prev.role, "assistant",
                    "ToolResult at index {i} must be preceded by assistant ToolUse"
                );
                let prev_use_ids = extract_tool_use_ids(prev);
                assert_eq!(
                    prev_use_ids, res_ids,
                    "orphaned ToolResult IDs at index {i} do not match ToolUse at index {}",
                    i - 1
                );
            }
        }
    }

    #[test]
    fn should_compact_at_75_percent() {
        assert!(should_compact(7500, 10000));
        assert!(should_compact(8000, 10000));
    }

    #[test]
    fn should_not_compact_below_threshold() {
        assert!(!should_compact(7000, 10000));
        assert!(!should_compact(0, 10000));
    }

    #[test]
    fn compact_plain_text_history_merges_adjacent_user_messages() {
        // 12 alternating messages: user(0), asst(1), ..., user(10), asst(11)
        let messages: Vec<Message> = (0..12)
            .map(|i| msg(if i % 2 == 0 { "user" } else { "assistant" }, &format!("msg{i}")))
            .collect();

        assert_eq!(find_safe_split_index(&messages, 6), 6);

        let compacted = compact_messages(&messages, 6);
        assert_valid_message_sequence(&compacted);

        // msg0 + summary + msg6 are all `user` and merged into compacted[0],
        // followed by msg7..msg11 (5 messages) => total 6 messages.
        assert_eq!(compacted.len(), 6);
        assert_eq!(compacted[0].role, "user");
        assert!(matches!(
            &compacted[0].content,
            MessageContent::Text(t)
                if t.contains("msg0") && t.contains("5 messages summarized") && t.contains("msg6")
        ));
        assert!(matches!(&compacted[1].content, MessageContent::Text(t) if t == "msg7"));
        assert!(matches!(&compacted[5].content, MessageContent::Text(t) if t == "msg11"));
    }

    #[test]
    fn compact_noop_when_short() {
        let messages: Vec<Message> = (0..5)
            .map(|i| msg(if i % 2 == 0 { "user" } else { "assistant" }, &format!("msg{i}")))
            .collect();
        assert_eq!(find_safe_split_index(&messages, 6), 1);

        let compacted = compact_messages(&messages, 6);
        assert_eq!(compacted.len(), messages.len());
        assert_valid_message_sequence(&compacted);

        // Exactly keep_recent + 2 messages also does not trigger compaction.
        let boundary_short: Vec<Message> = vec![
            msg("user", "mission"),
            asst_tool_use(&["t1"], None),
            user_tool_results(&["t1"]),
            asst_tool_use(&["t2"], None),
            user_tool_results(&["t2"]),
            asst_tool_use(&["t3"], None),
            user_tool_results(&["t3"]),
            msg("assistant", "done?"),
        ];
        assert_eq!(boundary_short.len(), 8);
        let compacted_short = compact_messages(&boundary_short, 6);
        assert_eq!(compacted_short.len(), 8);
    }

    #[test]
    fn compact_single_tool_calls_on_clean_boundary() {
        // [0] user mission + 5 tool-call turns = 11 messages.
        let messages = vec![
            msg("user", "Fix CI"),
            asst_tool_use(&["t1"], Some("step 1")),
            user_tool_results(&["t1"]),
            asst_tool_use(&["t2"], Some("step 2")),
            user_tool_results(&["t2"]),
            asst_tool_use(&["t3"], Some("step 3")),
            user_tool_results(&["t3"]),
            asst_tool_use(&["t4"], Some("step 4")),
            user_tool_results(&["t4"]),
            asst_tool_use(&["t5"], Some("step 5")),
            user_tool_results(&["t5"]),
        ];

        // keep_recent = 6 => raw_split = 5 (start of t3 turn).
        assert_eq!(find_safe_split_index(&messages, 6), 5);

        let compacted = compact_messages(&messages, 6);
        assert_valid_message_sequence(&compacted);

        // [0]: merged user(mission + summary), followed by t3, t4, t5 turns (6 msgs) => 7 msgs.
        assert_eq!(compacted.len(), 7);
        assert!(matches!(
            &compacted[0].content,
            MessageContent::Text(t) if t.contains("Fix CI") && t.contains("4 messages summarized")
        ));
        assert!(extract_tool_use_ids(&compacted[1]).contains("t3"));
        assert!(extract_tool_result_ids(&compacted[2]).contains("t3"));
        assert!(extract_tool_result_ids(&compacted[6]).contains("t5"));
    }

    #[test]
    fn find_safe_split_adjusts_left_when_landing_between_tool_use_and_result() {
        // [0] user mission + 5 tool-call turns = 11 messages.
        let messages = vec![
            msg("user", "Fix CI"),
            asst_tool_use(&["t1"], None),
            user_tool_results(&["t1"]),
            asst_tool_use(&["t2"], None),
            user_tool_results(&["t2"]),
            asst_tool_use(&["t3"], None), // index 5
            user_tool_results(&["t3"]),   // index 6  <-- naive split for keep_recent = 5
            asst_tool_use(&["t4"], None),
            user_tool_results(&["t4"]),
            asst_tool_use(&["t5"], None),
            user_tool_results(&["t5"]),
        ];

        // Naive split = 11 - 5 = 6, which lands right between t3 ToolUse (5) and ToolResult (6).
        // Must adjust left to 5 so t3 stays intact in the kept region.
        assert_eq!(find_safe_split_index(&messages, 5), 5);

        let compacted = compact_messages(&messages, 5);
        assert_valid_message_sequence(&compacted);
        assert_eq!(compacted.len(), 7);
        assert!(extract_tool_use_ids(&compacted[1]).contains("t3"));
        assert!(extract_tool_result_ids(&compacted[2]).contains("t3"));
    }

    #[test]
    fn compact_parallel_tool_calls_single_user_message() {
        // Single-turn multi-tool parallel calls (standard agent_loop layout).
        let messages = vec![
            msg("user", "Inspect repo"),
            asst_tool_use(&["p1a", "p1b", "p1c"], Some("read 3 files")),
            user_tool_results(&["p1a", "p1b", "p1c"]),
            asst_tool_use(&["p2a", "p2b"], Some("read 2 files")), // index 3
            user_tool_results(&["p2a", "p2b"]),                   // index 4 <-- naive split
            asst_tool_use(&["p3a", "p3b"], Some("grep")),
            user_tool_results(&["p3a", "p3b"]),
            asst_tool_use(&["p4"], Some("verify")),
            user_tool_results(&["p4"]),
        ];

        // len = 9, keep_recent = 5 => naive split = 4 (between p2 ToolUse and p2 ToolResult).
        assert_eq!(find_safe_split_index(&messages, 5), 3);

        let compacted = compact_messages(&messages, 5);
        assert_valid_message_sequence(&compacted);
        assert_eq!(compacted.len(), 7);
        assert_eq!(
            extract_tool_use_ids(&compacted[1]),
            HashSet::from(["p2a".to_string(), "p2b".to_string()])
        );
        assert_eq!(
            extract_tool_result_ids(&compacted[2]),
            HashSet::from(["p2a".to_string(), "p2b".to_string()])
        );
    }

    #[test]
    fn compact_parallel_tool_calls_separate_user_result_messages() {
        // Parallel tool results split across multiple consecutive user messages.
        let messages = vec![
            msg("user", "Inspect repo"),
            asst_tool_use(&["a1", "a2"], None), // index 1
            user_tool_results(&["a1"]),         // index 2
            user_tool_results(&["a2"]),         // index 3
            asst_tool_use(&["b1", "b2", "b3"], None), // index 4
            user_tool_results(&["b1"]),         // index 5
            user_tool_results(&["b2"]),         // index 6 <-- naive split for keep_recent = 5
            user_tool_results(&["b3"]),         // index 7
            asst_tool_use(&["c1"], None),       // index 8
            user_tool_results(&["c1"]),         // index 9
            msg("assistant", "summary"),        // index 10
        ];

        // len = 11, keep_recent = 5 => naive split = 6 (middle of group [4, 8)).
        // Must adjust left to 4 so b1/b2/b3 stay bound with their assistant message.
        assert_eq!(find_safe_split_index(&messages, 5), 4);

        let compacted = compact_messages(&messages, 5);
        assert_valid_message_sequence(&compacted);

        // Consecutive user(ToolResult) messages for b1/b2/b3 are also merged into one user msg.
        assert_eq!(
            extract_tool_use_ids(&compacted[1]),
            HashSet::from(["b1".to_string(), "b2".to_string(), "b3".to_string()])
        );
        assert_eq!(
            extract_tool_result_ids(&compacted[2]),
            HashSet::from(["b1".to_string(), "b2".to_string(), "b3".to_string()])
        );
    }

    #[test]
    fn find_safe_split_adjusts_right_when_first_group_would_drop_nothing() {
        // First tool group spans indices 1..6 (assistant + 4 separate user ToolResult msgs).
        let messages = vec![
            msg("user", "Inspect repo"),
            asst_tool_use(&["a1", "a2", "a3", "a4"], None), // index 1
            user_tool_results(&["a1"]),                     // index 2
            user_tool_results(&["a2"]),                     // index 3 <-- naive split for keep_recent = 6
            user_tool_results(&["a3"]),                     // index 4
            user_tool_results(&["a4"]),                     // index 5
            asst_tool_use(&["b1"], None),                   // index 6
            user_tool_results(&["b1"]),                     // index 7
            msg("assistant", "done soon"),                  // index 8
        ];

        // len = 9, keep_recent = 6 => naive split = 3 (inside [1, 6)).
        // Left boundary is 1 (would drop 0 messages), so adjust right to 6.
        assert_eq!(find_safe_split_index(&messages, 6), 6);

        let compacted = compact_messages(&messages, 6);
        assert_valid_message_sequence(&compacted);
        assert_eq!(compacted.len(), 4);
        assert!(matches!(
            &compacted[0].content,
            MessageContent::Text(t) if t.contains("5 messages summarized")
        ));
        assert!(extract_tool_use_ids(&compacted[1]).contains("b1"));
        assert!(extract_tool_result_ids(&compacted[2]).contains("b1"));
    }

    #[test]
    fn find_safe_split_returns_one_when_only_one_atomic_group_exists() {
        let messages = vec![
            msg("user", "Inspect repo"),
            asst_tool_use(&["a1", "a2"], None),
            user_tool_results(&["a1"]),
            user_tool_results(&["a2"]),
        ];
        // Naive split = 4 - 1 = 3, inside [1, 4). Left = 1, right = 4 == len -> must return 1.
        assert_eq!(find_safe_split_index(&messages, 1), 1);

        // compact_messages must safely leave it untouched rather than wiping all turns.
        let compacted = compact_messages(&messages, 1);
        assert_eq!(compacted.len(), messages.len());
    }

    #[test]
    fn compact_handles_blocks_in_initial_message_and_repeated_compaction() {
        let mut messages = vec![
            Message {
                role: "user".to_string(),
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text: "Mission in blocks".to_string(),
                }]),
            },
            asst_tool_use(&["t1"], None),
            user_tool_results(&["t1"]),
            asst_tool_use(&["t2"], None),
            user_tool_results(&["t2"]),
            asst_tool_use(&["t3"], None),
            user_tool_results(&["t3"]),
            asst_tool_use(&["t4"], None),
            user_tool_results(&["t4"]),
        ];

        // First compaction.
        messages = compact_messages(&messages, 4);
        assert_valid_message_sequence(&messages);
        assert_eq!(messages.len(), 5);
        assert!(matches!(
            &messages[0].content,
            MessageContent::Blocks(blocks) if blocks.len() == 2
        ));

        // Append more turns and compact a second time.
        messages.push(asst_tool_use(&["t5"], None));
        messages.push(user_tool_results(&["t5"]));
        messages.push(asst_tool_use(&["t6"], None));
        messages.push(user_tool_results(&["t6"]));

        let compacted_twice = compact_messages(&messages, 4);
        assert_valid_message_sequence(&compacted_twice);
        assert_eq!(compacted_twice.len(), 5);
        assert!(extract_tool_use_ids(&compacted_twice[1]).contains("t5"));
        assert!(extract_tool_result_ids(&compacted_twice[4]).contains("t6"));
    }

    #[test]
    fn find_safe_split_handles_empty_and_single_message() {
        assert_eq!(find_safe_split_index(&[], 6), 0);
        assert_eq!(find_safe_split_index(&[msg("user", "only")], 6), 1);
    }
}
