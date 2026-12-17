//! Token-aware two-tier context compaction.
//!
//! Tier 1 (`mask_old_tool_results`) folds oversized `ToolResult` bodies from
//! older turns once prompt tokens reach the soft watermark (65%).
//! Tier 2 (`compact_messages`) compacts middle turns once estimated tokens still
//! reach the hard watermark (80%), preserving `messages[0]`, atomic
//! `ToolUse`/`ToolResult` turns, and strict role alternation.

use decipher_providers::types::{ContentBlock, Message, MessageContent};

/// Soft watermark: trigger Layer 1 observation masking.
pub const MASK_THRESHOLD: f64 = 0.65;
/// Hard watermark: trigger Layer 2 compaction when masking is insufficient.
pub const HARD_COMPACT_THRESHOLD: f64 = 0.80;

const MASKED_PREFIX: &str = "[tool_result omitted:";

/// Returns true if `prompt_tokens` reaches the soft threshold (65%) for observation masking.
pub fn should_mask(prompt_tokens: u32, context_window: u32) -> bool {
    if context_window == 0 || prompt_tokens == 0 {
        return false;
    }
    prompt_tokens as f64 / context_window as f64 >= MASK_THRESHOLD
}

/// Returns true if `prompt_tokens` reaches the hard threshold (80%) for Layer 2 compaction.
pub fn should_hard_compact(prompt_tokens: u32, context_window: u32) -> bool {
    if context_window == 0 || prompt_tokens == 0 {
        return false;
    }
    prompt_tokens as f64 / context_window as f64 >= HARD_COMPACT_THRESHOLD
}

/// Returns true if `prompt_tokens` reaches 75% of `context_window`.
pub fn should_compact(prompt_tokens: u32, context_window: u32) -> bool {
    if context_window == 0 || prompt_tokens == 0 {
        return false;
    }
    prompt_tokens as f64 / context_window as f64 >= 0.75
}

/// Rough token estimate (~4 bytes per token) across all messages for compaction budgeting.
pub fn estimate_message_tokens(messages: &[Message]) -> u32 {
    let total_bytes: usize = messages
        .iter()
        .map(|m| {
            let content_bytes = match &m.content {
                MessageContent::Text(t) => t.len(),
                MessageContent::Blocks(blocks) => blocks
                    .iter()
                    .map(|b| match b {
                        ContentBlock::Text { text } => text.len(),
                        ContentBlock::ToolUse { name, input, .. } => {
                            name.len() + input.to_string().len()
                        }
                        ContentBlock::ToolResult { content, .. } => content.len(),
                    })
                    .sum(),
            };
            m.role.len() + content_bytes
        })
        .sum();
    total_bytes.div_ceil(4) as u32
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

/// Fold oversized `ToolResult` contents in turns older than `keep_recent_turns`.
///
/// Preserves `messages[0]`, all `assistant` messages, all `tool_use_id` and `is_error`
/// fields, short results (`<= max_result_chars`), and recent turns verbatim.
pub fn mask_old_tool_results(
    messages: &[Message],
    keep_recent_turns: usize,
    max_result_chars: usize,
) -> Vec<Message> {
    if messages.len() <= 1 {
        return messages.to_vec();
    }

    let groups = atomic_groups(messages);
    if groups.len() <= keep_recent_turns {
        return messages.to_vec();
    }

    let mask_end = if keep_recent_turns == 0 {
        messages.len()
    } else {
        groups[groups.len() - keep_recent_turns].0
    };

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            if idx == 0 || idx >= mask_end || msg.role != "user" {
                return msg.clone();
            }
            match &msg.content {
                MessageContent::Blocks(blocks) => {
                    let masked_blocks = blocks
                        .iter()
                        .map(|block| match block {
                            ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                is_error,
                            } => ContentBlock::ToolResult {
                                tool_use_id: tool_use_id.clone(),
                                content: mask_tool_result_content(
                                    content,
                                    *is_error,
                                    max_result_chars,
                                ),
                                is_error: *is_error,
                            },
                            other => other.clone(),
                        })
                        .collect();
                    Message {
                        role: msg.role.clone(),
                        content: MessageContent::Blocks(masked_blocks),
                    }
                }
                MessageContent::Text(_) => msg.clone(),
            }
        })
        .collect()
}

fn mask_tool_result_content(content: &str, is_error: bool, max_result_chars: usize) -> String {
    if content.starts_with(MASKED_PREFIX) {
        return content.to_string();
    }
    let char_count = content.chars().count();
    if char_count <= max_result_chars {
        return content.to_string();
    }

    let mut meta: Vec<String> = vec![format!("{} chars", format_thousands(char_count))];
    if let Some(tool) = extract_tool_name(content) {
        meta.push(format!("tool={tool}"));
    }
    if let Some(exit) = extract_exit_code(content) {
        meta.push(format!("exit={exit}"));
    }
    if is_error {
        meta.push("error=true".to_string());
    }
    if let Some(saved) = extract_saved_path(content) {
        meta.push(format!("saved at {saved}"));
    } else if let Some(path) = extract_file_path(content) {
        meta.push(format!("path={path}"));
    }

    let placeholder = format!("{MASKED_PREFIX} {}]", meta.join(", "));
    if placeholder.len() < content.len() {
        placeholder
    } else {
        content.to_string()
    }
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn extract_tool_name(content: &str) -> Option<&str> {
    let first_line = content.lines().next()?;
    let rest = first_line.strip_prefix("[Tool result: ")?;
    let name = rest.strip_suffix(']')?.trim();
    if name.is_empty() { None } else { Some(name) }
}

fn extract_exit_code(content: &str) -> Option<&str> {
    for line in content.lines().take(6) {
        if let Some(rest) = line.strip_prefix("Exit code:") {
            let code = rest.trim().split_whitespace().next()?;
            if !code.is_empty() {
                return Some(code);
            }
        }
    }
    None
}

fn extract_saved_path(content: &str) -> Option<&str> {
    let marker = "[Full output saved to: ";
    let idx = content.rfind(marker)?;
    let rest = &content[idx + marker.len()..];
    let end = rest
        .find(" —")
        .or_else(|| rest.find(']'))
        .unwrap_or(rest.len());
    let path = rest[..end].trim();
    if path.is_empty() { None } else { Some(path) }
}

fn extract_file_path(content: &str) -> Option<&str> {
    for line in content.lines().take(4) {
        if let Some(rest) = line.strip_prefix("Path:") {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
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

    fn tool_result_msg(results: &[(&str, &str, bool)]) -> Message {
        let blocks = results
            .iter()
            .map(|(id, content, is_error)| ContentBlock::ToolResult {
                tool_use_id: (*id).to_string(),
                content: (*content).to_string(),
                is_error: *is_error,
            })
            .collect();
        Message {
            role: "user".to_string(),
            content: MessageContent::Blocks(blocks),
        }
    }

    fn first_tool_result(msg: &Message) -> (&str, &str, bool) {
        match &msg.content {
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .find_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => Some((tool_use_id.as_str(), content.as_str(), *is_error)),
                    _ => None,
                })
                .expect("expected ToolResult block"),
            _ => panic!("expected Blocks content"),
        }
    }

    #[test]
    fn watermark_thresholds_match_65_and_80_percent() {
        assert!(!should_mask(6499, 10000));
        assert!(should_mask(6500, 10000));
        assert!(!should_mask(0, 10000));
        assert!(!should_mask(7000, 0));

        assert!(!should_hard_compact(7999, 10000));
        assert!(should_hard_compact(8000, 10000));
        assert!(!should_hard_compact(0, 10000));
        assert!(!should_hard_compact(9000, 0));
    }

    #[test]
    fn mask_old_tool_results_preserves_recent_turns_and_folds_older_results() {
        let large_exec_ok = format!(
            "[Tool result: exec_command]\nCommand: cargo test\nExit code: 0\nOutput:\n{}\n\n\
             [Full output saved to: /tmp/decipher/s1/exec_command_1.log — use read_file or grep_search to inspect]",
            "test result line ok\n".repeat(700)
        );
        let large_exec_err = format!(
            "[Tool result: exec_command]\nCommand: docker build .\nExit code: 1 (FAILED)\nOutput:\n{}",
            "build failure trace line\n".repeat(400)
        );
        let large_file_read = format!(
            "[Tool result: read_file]\nPath: /workspace/src/main.rs\nContent:\n{}",
            "fn example() {}\n".repeat(300)
        );
        let recent_result_1 = format!(
            "[Tool result: exec_command]\nCommand: cargo check\nExit code: 0\nOutput:\n{}",
            "recent output line 1\n".repeat(200)
        );
        let recent_result_2 = format!(
            "[Tool result: read_file]\nPath: /workspace/Cargo.toml\nContent:\n{}",
            "recent output line 2\n".repeat(200)
        );

        let messages = vec![
            msg("user", "Fix build failure"),
            asst_tool_use(&["c1"], Some("Run tests first")),
            tool_result_msg(&[("c1", &large_exec_ok, false)]),
            asst_tool_use(&["c2", "c3"], Some("Inspect docker and main.rs")),
            tool_result_msg(&[
                ("c2", &large_exec_err, true),
                ("c3", &large_file_read, false),
            ]),
            asst_tool_use(&["c4"], Some("Verify check")),
            tool_result_msg(&[("c4", &recent_result_1, false)]),
            asst_tool_use(&["c5"], Some("Read Cargo.toml")),
            tool_result_msg(&[("c5", &recent_result_2, false)]),
        ];

        let before_tokens = estimate_message_tokens(&messages);
        let masked = mask_old_tool_results(&messages, 2, 400);
        let after_tokens = estimate_message_tokens(&masked);

        // Protocol & structure remain strictly valid; all tool_use_ids preserved.
        assert_valid_message_sequence(&masked);
        assert_eq!(masked.len(), messages.len());
        assert!(
            after_tokens * 2 < before_tokens,
            "expected substantial token reduction: before={before_tokens}, after={after_tokens}"
        );

        // Assistant reasoning and tool_use structure remain untouched.
        assert!(matches!(
            &masked[1].content,
            MessageContent::Blocks(blocks)
                if matches!(&blocks[0], ContentBlock::Text { text } if text == "Run tests first")
        ));

        // Turn 1 (old): masked with char count, tool name, exit=0, and saved log path.
        let (id1, body1, err1) = first_tool_result(&masked[2]);
        assert_eq!(id1, "c1");
        assert!(!err1);
        assert!(body1.starts_with("[tool_result omitted:"));
        assert!(body1.contains("chars"));
        assert!(body1.contains("tool=exec_command"));
        assert!(body1.contains("exit=0"));
        assert!(body1.contains("saved at /tmp/decipher/s1/exec_command_1.log"));

        // Turn 2 (old, parallel): both tool_use_ids & error flags preserved.
        if let MessageContent::Blocks(blocks) = &masked[4].content {
            assert_eq!(blocks.len(), 2);
            match &blocks[0] {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    assert_eq!(tool_use_id, "c2");
                    assert!(*is_error);
                    assert!(content.contains("exit=1"));
                    assert!(content.contains("error=true"));
                }
                _ => panic!("expected ToolResult"),
            }
            match &blocks[1] {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    assert_eq!(tool_use_id, "c3");
                    assert!(!*is_error);
                    assert!(content.contains("tool=read_file"));
                    assert!(content.contains("path=/workspace/src/main.rs"));
                }
                _ => panic!("expected ToolResult"),
            }
        } else {
            panic!("expected Blocks for turn 2");
        }

        // Most recent 2 turns (c4, c5) are preserved verbatim.
        let (id4, body4, _) = first_tool_result(&masked[6]);
        assert_eq!(id4, "c4");
        assert_eq!(body4, recent_result_1);

        let (id5, body5, _) = first_tool_result(&masked[8]);
        assert_eq!(id5, "c5");
        assert_eq!(body5, recent_result_2);
    }

    #[test]
    fn mask_old_tool_results_keeps_short_results_and_is_idempotent() {
        let short_body = "[Tool result: exec_command]\nExit code: 0\nOutput:\nok";
        let long_body = "x".repeat(2000);
        let messages = vec![
            msg("user", "mission"),
            asst_tool_use(&["t1"], None),
            tool_result_msg(&[("t1", short_body, false)]),
            asst_tool_use(&["t2"], None),
            tool_result_msg(&[("t2", &long_body, false)]),
            asst_tool_use(&["t3"], None),
            tool_result_msg(&[("t3", &long_body, false)]),
        ];

        let once = mask_old_tool_results(&messages, 1, 400);
        assert_valid_message_sequence(&once);

        // Short result (t1) kept verbatim; old long result (t2) masked; recent (t3) kept verbatim.
        assert_eq!(first_tool_result(&once[2]).1, short_body);
        assert!(first_tool_result(&once[4]).1.starts_with("[tool_result omitted:"));
        assert_eq!(first_tool_result(&once[6]).1, long_body);

        // Second pass must be idempotent.
        let twice = mask_old_tool_results(&once, 1, 400);
        assert_eq!(first_tool_result(&twice[4]).1, first_tool_result(&once[4]).1);
    }

    #[test]
    fn mask_old_tool_results_noop_when_turns_within_keep_limit() {
        let long_body = "a".repeat(2000);
        let messages = vec![
            msg("user", "mission"),
            asst_tool_use(&["t1"], None),
            tool_result_msg(&[("t1", &long_body, false)]),
            asst_tool_use(&["t2"], None),
            tool_result_msg(&[("t2", &long_body, false)]),
        ];

        let masked = mask_old_tool_results(&messages, 2, 400);
        assert_eq!(first_tool_result(&masked[2]).1, long_body);
        assert_eq!(first_tool_result(&masked[4]).1, long_body);
    }
}
