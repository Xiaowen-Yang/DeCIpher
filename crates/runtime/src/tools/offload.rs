//! UTF-8-safe output preview and disk offloading for oversized tool outputs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::ToolContext;

static OFFLOAD_SEQ: AtomicU64 = AtomicU64::new(1);

/// Result of preparing a tool output for LLM consumption.
#[derive(Debug, Clone)]
pub struct OffloadResult {
    /// Text returned to the LLM (original output or head/tail preview with file path).
    pub preview: String,
    /// Path containing the complete output when truncated.
    pub offloaded_path: Option<PathBuf>,
    /// Whether the output exceeded the byte limit and was truncated.
    pub truncated: bool,
}

/// Largest valid UTF-8 char boundary `<= max_bytes`.
pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Smallest valid UTF-8 char boundary `>= min_bytes`.
pub fn ceil_char_boundary(s: &str, min_bytes: usize) -> usize {
    let mut idx = min_bytes.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Truncate `s` to at most `max_bytes` bytes on a UTF-8 char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    &s[..floor_char_boundary(s, max_bytes)]
}

/// Return `output` as-is when within `limit` bytes; otherwise write the full
/// output to `<offload_dir>/<tool>_<seq>.log` and return a UTF-8-safe head/tail preview.
pub async fn offload_if_large(
    tool: &str,
    output: &str,
    limit: usize,
    ctx: &ToolContext,
) -> OffloadResult {
    if output.len() <= limit {
        return OffloadResult {
            preview: output.to_string(),
            offloaded_path: None,
            truncated: false,
        };
    }

    let path = write_offload_file(tool, output, ctx).await;
    let preview = format_head_tail_preview(output, limit, path.as_deref());

    OffloadResult {
        preview,
        offloaded_path: path,
        truncated: true,
    }
}

/// Return `content` as-is when within `limit` bytes; otherwise return a
/// UTF-8-safe head/tail preview pointing to `existing_path`.
pub fn preview_existing_file(content: &str, limit: usize, existing_path: &Path) -> OffloadResult {
    if content.len() <= limit {
        return OffloadResult {
            preview: content.to_string(),
            offloaded_path: None,
            truncated: false,
        };
    }

    let preview = format_head_tail_preview(content, limit, Some(existing_path));
    OffloadResult {
        preview,
        offloaded_path: Some(existing_path.to_path_buf()),
        truncated: true,
    }
}

/// Build a UTF-8-safe head + omitted stats + tail preview within `limit` bytes.
fn format_head_tail_preview(output: &str, limit: usize, full_path: Option<&Path>) -> String {
    // Allocate 40% to head and 60% to tail so final compiler/test errors stay visible.
    let head_budget = if limit >= 5 { limit * 2 / 5 } else { limit / 2 };
    let tail_budget = limit.saturating_sub(head_budget);

    let raw_head_end = floor_char_boundary(output, head_budget);
    let raw_tail_start = ceil_char_boundary(output, output.len().saturating_sub(tail_budget));

    let head_end = snap_head_to_line(output, raw_head_end);
    let tail_start = snap_tail_to_line(output, raw_tail_start).max(head_end);

    let head = &output[..head_end];
    let omitted = &output[head_end..tail_start];
    let tail = &output[tail_start..];

    let omitted_bytes = omitted.len();
    let omitted_lines = omitted.lines().count();
    let total_bytes = output.len();
    let total_lines = output.lines().count();

    let mut out = String::new();
    if !head.is_empty() {
        out.push_str(head);
        if !head.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "... [omitted {omitted_lines} lines / {omitted_bytes} bytes of {total_lines} lines / {total_bytes} bytes total] ..."
    ));
    if !tail.is_empty() {
        out.push('\n');
        out.push_str(tail);
    }

    if let Some(path) = full_path {
        out.push_str(&format!(
            "\n\n[Full output saved to: {} — use read_file or grep_search to inspect]",
            path.display()
        ));
    }

    out
}

fn snap_head_to_line(s: &str, head_end: usize) -> usize {
    let min_pos = ceil_char_boundary(s, head_end / 2);
    if min_pos >= head_end {
        return head_end;
    }
    match s[min_pos..head_end].rfind('\n') {
        Some(rel) => min_pos + rel,
        None => head_end,
    }
}

fn snap_tail_to_line(s: &str, tail_start: usize) -> usize {
    let tail_len = s.len().saturating_sub(tail_start);
    let max_pos = floor_char_boundary(s, tail_start + tail_len / 2);
    if max_pos <= tail_start {
        return tail_start;
    }
    match s[tail_start..max_pos].find('\n') {
        Some(rel) => tail_start + rel + 1,
        None => tail_start,
    }
}

fn resolve_offload_dir(ctx: &ToolContext) -> PathBuf {
    if let Some(ref dir) = ctx.offload_dir {
        return dir.clone();
    }
    let session = sanitize_segment(&ctx.session_id);
    std::env::temp_dir().join("decipher").join(session)
}

fn sanitize_segment(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

async fn write_offload_file(tool: &str, output: &str, ctx: &ToolContext) -> Option<PathBuf> {
    let dir = resolve_offload_dir(ctx);
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return None;
    }
    let seq = OFFLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
    let filename = format!("{}_{}.log", sanitize_segment(tool), seq);
    let path = dir.join(filename);
    tokio::fs::write(&path, output).await.ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx(dir: &Path) -> ToolContext {
        ToolContext {
            workspace: dir.to_string_lossy().to_string(),
            on_exec_output: None,
            mcp_clients: None,
            api_key: String::new(),
            model: String::new(),
            base_url: None,
            event_tx: None,
            depth: 0,
            policy_mode: decipher_policy::PolicyMode::Auto,
            session_id: "test-session".to_string(),
            offload_dir: Some(dir.to_path_buf()),
        }
    }

    #[tokio::test]
    async fn normal_output_does_not_offload() {
        let dir = tempfile::TempDir::new().unwrap();
        let ctx = test_ctx(dir.path());
        let text = "line 1\nline 2\nok";

        let res = offload_if_large("exec_command", text, 100, &ctx).await;
        assert!(!res.truncated);
        assert!(res.offloaded_path.is_none());
        assert_eq!(res.preview, text);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn oversized_output_offloads_and_preserves_head_and_tail() {
        let dir = tempfile::TempDir::new().unwrap();
        let ctx = test_ctx(dir.path());

        let mut lines = Vec::new();
        lines.push("HEADER_START: cargo test --workspace".to_string());
        for i in 0..200 {
            lines.push(format!("compiling module_{i:03} ... ok"));
        }
        lines.push("ERROR_END: assertion failed at src/main.rs:42".to_string());
        let full = lines.join("\n");

        let res = offload_if_large("exec_command", &full, 400, &ctx).await;
        assert!(res.truncated);
        let path = res.offloaded_path.expect("expected offloaded log file");
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);

        assert!(res.preview.contains("HEADER_START: cargo test --workspace"));
        assert!(res.preview.contains("ERROR_END: assertion failed at src/main.rs:42"));
        assert!(res.preview.contains("omitted"));
        assert!(res.preview.contains(&path.display().to_string()));
    }

    #[tokio::test]
    async fn utf8_multibyte_boundaries_never_panic() {
        let dir = tempfile::TempDir::new().unwrap();
        let ctx = test_ctx(dir.path());

        // Mix of 3-byte Chinese chars and 4-byte emojis with no newlines.
        let text = "编译失败🔥".repeat(80);
        for limit in [1, 2, 3, 5, 11, 25, 99, 100, 101] {
            let res = offload_if_large("exec_command", &text, limit, &ctx).await;
            assert!(res.truncated);
            assert!(res.offloaded_path.is_some());
            assert!(res.preview.contains("omitted"));
        }

        // Also test multi-line UTF-8 text.
        let multiline = (0..60)
            .map(|i| format!("第{i}行：🚀 检查配置失败"))
            .collect::<Vec<_>>()
            .join("\n");
        let res = offload_if_large("exec_command", &multiline, 250, &ctx).await;
        assert!(res.truncated);
        assert!(res.preview.contains("第0行"));
        assert!(res.preview.contains("第59行"));
        assert_eq!(
            std::fs::read_to_string(res.offloaded_path.unwrap()).unwrap(),
            multiline
        );
    }

    #[test]
    fn truncate_utf8_handles_chinese_and_emoji() {
        let s = "你好世界🚀测试";
        for max_bytes in 0..=s.len() + 2 {
            let cut = truncate_utf8(s, max_bytes);
            assert!(cut.len() <= max_bytes);
            assert!(s.starts_with(cut));
        }
    }

    #[test]
    fn preview_existing_file_points_to_original_path() {
        let path = Path::new("/tmp/sample.log");
        let content = format!(
            "FIRST_LINE\n{}\nLAST_LINE",
            "middle line data\n".repeat(100)
        );
        let res = preview_existing_file(&content, 200, path);
        assert!(res.truncated);
        assert_eq!(res.offloaded_path.as_deref(), Some(path));
        assert!(res.preview.contains("FIRST_LINE"));
        assert!(res.preview.contains("LAST_LINE"));
        assert!(res.preview.contains("/tmp/sample.log"));
    }
}
