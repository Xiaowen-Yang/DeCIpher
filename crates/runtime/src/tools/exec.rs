//! exec_command and kubectl tool handlers.
//!
//! Port source: `agents/executor/tools.js` exec_command / kubectl_* handlers.

use super::offload::{offload_if_large, truncate_utf8};
use super::{resolve_path, ToolContext, ToolOutput};
use crate::output_parser::{self, ParsedOutput};
use serde_json::Value;
use std::time::Duration;
use tokio::process::Command;

const EXEC_TIMEOUT_SECS: u64 = 120;
const OUTPUT_LIMIT: usize = 4000;
const OUTPUT_LIMIT_FAILURE: usize = 8000;

/// Run an arbitrary shell command.
pub async fn run(args: &Value, ctx: &ToolContext) -> Result<ToolOutput, crate::RuntimeError> {
    let cmd = args
        .get("cmd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if cmd.trim().is_empty() {
        return Ok(ToolOutput::err(
            "No command provided",
            "[Tool result: exec_command]\nError: `cmd` argument is required",
        ));
    }

    let workdir = args
        .get("workdir")
        .and_then(Value::as_str)
        .map(|p| resolve_path(&ctx.workspace, p))
        .unwrap_or_else(|| std::path::PathBuf::from(&ctx.workspace));

    let on_output = ctx.on_exec_output.clone();
    let result = exec_shell(&cmd, &workdir, EXEC_TIMEOUT_SECS, on_output).await;

    let limit = if result.exit_code != 0 {
        OUTPUT_LIMIT_FAILURE
    } else {
        OUTPUT_LIMIT
    };
    let output = result.output.clone();
    let prepared = offload_if_large("exec_command", &output, limit, ctx).await;
    let preview = prepared.preview;

    let status_tag = if result.exit_code != 0 { " (FAILED)" } else { "" };
    let llm_text = format!(
        "[Tool result: exec_command]\nCommand: {}\nExit code: {}{}\nOutput:\n{}",
        cmd,
        result.exit_code,
        status_tag,
        if preview.is_empty() { "(no output)" } else { &preview }
    );

    let success = result.exit_code == 0;
    let summary = if success {
        format!("exit 0 — {} chars", output.len())
    } else {
        format!("exit {} — {}", result.exit_code, truncate_summary(&output, 80))
    };

    // Parse structured output for TUI smart-card rendering (display only, never sent to LLM).
    let parsed = output_parser::parse_output(&cmd, &output, result.exit_code);
    let parsed_output = match parsed {
        ParsedOutput::Generic => None,
        other => Some(other),
    };

    Ok(ToolOutput {
        success,
        summary,
        llm_text,
        exit_code: Some(result.exit_code),
        raw_output: Some(output),
        parsed_output,
    })
}

/// Run a kubectl subcommand generically (get / describe).
pub async fn kubectl(
    args: &Value,
    ctx: &ToolContext,
    subcommand: &str,
) -> Result<ToolOutput, crate::RuntimeError> {
    let resource = args
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or("pods");
    let namespace = args.get("namespace").and_then(Value::as_str);
    let output_fmt = args.get("output").and_then(Value::as_str);
    let selector = args.get("selector").and_then(Value::as_str);
    let name = args.get("name").and_then(Value::as_str).unwrap_or("");

    let mut parts: Vec<String> = vec!["kubectl".to_string(), subcommand.to_string()];
    parts.push(resource.to_string());
    if !name.is_empty() {
        parts.push(name.to_string());
    }
    if let Some(ns) = namespace {
        parts.push(format!("-n {ns}"));
    }
    if let Some(fmt) = output_fmt {
        parts.push(format!("-o {fmt}"));
    }
    if let Some(sel) = selector {
        parts.push(format!("-l {sel}"));
    }

    let cmd = parts.join(" ");
    run_kubectl_cmd(&cmd, ctx).await
}

/// Run kubectl logs.
pub async fn kubectl_logs(
    args: &Value,
    ctx: &ToolContext,
) -> Result<ToolOutput, crate::RuntimeError> {
    let pod = match args.get("pod").and_then(Value::as_str) {
        Some(p) => p,
        None => {
            return Ok(ToolOutput::err(
                "pod name required",
                "[Tool result: kubectl_logs]\nError: `pod` argument is required",
            ))
        }
    };
    let namespace = args.get("namespace").and_then(Value::as_str);
    let container = args.get("container").and_then(Value::as_str);
    let previous = args
        .get("previous")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tail = args.get("tail").and_then(Value::as_u64).unwrap_or(200);

    let mut parts: Vec<String> = vec![
        "kubectl".to_string(),
        "logs".to_string(),
        pod.to_string(),
    ];
    if let Some(ns) = namespace {
        parts.push(format!("-n {ns}"));
    }
    if let Some(c) = container {
        parts.push(format!("-c {c}"));
    }
    if previous {
        parts.push("--previous".to_string());
    }
    parts.push(format!("--tail={tail}"));

    run_kubectl_cmd(&parts.join(" "), ctx).await
}

/// Run kubectl get events.
pub async fn kubectl_events(
    args: &Value,
    ctx: &ToolContext,
) -> Result<ToolOutput, crate::RuntimeError> {
    let namespace = args.get("namespace").and_then(Value::as_str);
    let field_selector = args.get("field_selector").and_then(Value::as_str);

    let ns_flag = namespace
        .map(|ns| format!("-n {ns}"))
        .unwrap_or_else(|| "--all-namespaces".to_string());
    let mut parts: Vec<&str> = vec![
        "kubectl",
        "get",
        "events",
        &ns_flag,
        "--sort-by=.lastTimestamp",
    ];
    let fs_owned;
    if let Some(fs) = field_selector {
        fs_owned = format!("--field-selector={fs}");
        parts.push(&fs_owned);
    }
    let cmd = parts.join(" ");
    run_kubectl_cmd(&cmd, ctx).await
}

// ── Internal helpers ──────────────────────────────────────────────────────────

struct ExecResult {
    exit_code: i32,
    output: String,
}

async fn exec_shell(
    cmd: &str,
    workdir: &std::path::Path,
    timeout_secs: u64,
    on_output: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> ExecResult {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(workdir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return ExecResult {
                exit_code: 1,
                output: format!("Failed to spawn: {e}"),
            }
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Stream stdout and stderr line-by-line in parallel, forwarding each
    // line to the TUI via on_output for real-time display.
    let tx_clone = on_output.clone();
    let stdout_task = tokio::spawn(async move {
        let mut lines = Vec::new();
        if let Some(out) = stdout {
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(ref tx) = tx_clone {
                    let _ = tx.send(line.clone());
                }
                lines.push(line);
            }
        }
        lines
    });

    let tx_clone2 = on_output.clone();
    let stderr_task = tokio::spawn(async move {
        let mut lines = Vec::new();
        if let Some(err) = stderr {
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(ref tx) = tx_clone2 {
                    let _ = tx.send(line.clone());
                }
                lines.push(line);
            }
        }
        lines
    });

    // Wait for process with timeout.
    let exit_code = match tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        child.wait(),
    )
    .await
    {
        Ok(Ok(status)) => status.code().unwrap_or(-1),
        Ok(Err(_)) => 1,
        Err(_) => {
            let _ = child.kill().await;
            if let Some(ref tx) = on_output {
                let _ = tx.send("[Timed out]".to_string());
            }
            124
        }
    };

    // Collect output for the tool result.
    let stdout_lines = stdout_task.await.unwrap_or_default();
    let stderr_lines = stderr_task.await.unwrap_or_default();
    let mut output = stdout_lines.join("\n");
    if !stderr_lines.is_empty() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&stderr_lines.join("\n"));
    }
    if exit_code == 124 {
        output.push_str("\n[Timed out]");
    }

    ExecResult {
        exit_code,
        output: output.trim_end().to_string(),
    }
}

async fn run_kubectl_cmd(cmd: &str, ctx: &ToolContext) -> Result<ToolOutput, crate::RuntimeError> {
    let workdir = std::path::PathBuf::from(&ctx.workspace);
    let result = exec_shell(cmd, &workdir, 30, None).await;
    let success = result.exit_code == 0;
    let limit = if success {
        OUTPUT_LIMIT
    } else {
        OUTPUT_LIMIT_FAILURE
    };
    let prepared = offload_if_large("kubectl", &result.output, limit, ctx).await;
    let llm_text = format!(
        "[Tool result: kubectl]\nCommand: {}\nExit code: {}\nOutput:\n{}",
        cmd,
        result.exit_code,
        if prepared.preview.is_empty() {
            "(no output)"
        } else {
            &prepared.preview
        }
    );
    let summary = if success {
        truncate_summary(&result.output, 80)
    } else {
        format!("exit {}", result.exit_code)
    };
    Ok(ToolOutput {
        success,
        summary,
        llm_text,
        exit_code: Some(result.exit_code),
        raw_output: Some(result.output),
        parsed_output: None,
    })
}

fn truncate_summary(s: &str, max: usize) -> String {
    let first_line = s.lines().next().unwrap_or("").trim();
    if first_line.len() <= max {
        first_line.to_string()
    } else {
        format!("{}…", truncate_utf8(first_line, max))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolContext {
        ToolContext {
            workspace: std::env::temp_dir().to_string_lossy().to_string(),
            on_exec_output: None,
            mcp_clients: None,
            api_key: String::new(),
            model: String::new(),
            base_url: None,
            event_tx: None,
            depth: 0,
            policy_mode: decipher_policy::PolicyMode::Auto,
            session_id: String::new(),
            offload_dir: None,
        }
    }

    #[tokio::test]
    async fn exec_echo_succeeds() {
        let args = serde_json::json!({ "cmd": "echo hello_world" });
        let out = run(&args, &ctx()).await.unwrap();
        assert!(out.success);
        assert!(out.raw_output.as_deref().unwrap_or("").contains("hello_world"));
        assert_eq!(out.exit_code, Some(0));
    }

    #[tokio::test]
    async fn exec_nonzero_exit_is_failure() {
        let args = serde_json::json!({ "cmd": "exit 42" });
        let out = run(&args, &ctx()).await.unwrap();
        assert!(!out.success);
        assert_eq!(out.exit_code, Some(42));
        assert!(out.llm_text.contains("FAILED"));
    }

    #[tokio::test]
    async fn exec_empty_cmd_is_error() {
        let args = serde_json::json!({ "cmd": "" });
        let out = run(&args, &ctx()).await.unwrap();
        assert!(!out.success);
    }

    #[tokio::test]
    async fn exec_captures_stderr() {
        let args = serde_json::json!({ "cmd": "echo stderr_line >&2" });
        let out = run(&args, &ctx()).await.unwrap();
        assert!(out.raw_output.as_deref().unwrap_or("").contains("stderr_line"));
    }

    #[tokio::test]
    async fn exec_oversized_failure_offloads_and_preserves_head_tail() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut c = ctx();
        c.workspace = dir.path().to_string_lossy().to_string();
        c.offload_dir = Some(dir.path().to_path_buf());

        let cmd = "echo 'BUILD_HEAD: starting build'; \
                   i=0; while [ $i -lt 300 ]; do echo \"log_line_$i: compiling 中文模块 🚀 payload_padding_data\"; i=$((i+1)); done; \
                   echo 'FATAL_TAIL: error[E0308] mismatched types at src/lib.rs:99' >&2; \
                   exit 1";
        let args = serde_json::json!({ "cmd": cmd });
        let out = run(&args, &c).await.unwrap();

        assert!(!out.success);
        assert_eq!(out.exit_code, Some(1));
        assert!(out.llm_text.contains("BUILD_HEAD: starting build"));
        assert!(out.llm_text.contains("FATAL_TAIL: error[E0308] mismatched types at src/lib.rs:99"));
        assert!(out.llm_text.contains("Full output saved to:"));

        // Locate the offloaded log and verify grep_search can inspect middle lines.
        let log_file = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("log"))
            .expect("expected offloaded .log file");
        let saved = std::fs::read_to_string(&log_file).unwrap();
        assert!(saved.contains("log_line_150"));
        assert!(saved.contains("FATAL_TAIL"));

        let grep_args = serde_json::json!({
            "pattern": "log_line_150",
            "path": log_file.to_string_lossy().as_ref()
        });
        let grep_out = crate::tools::search::grep(&grep_args, &c).await.unwrap();
        assert!(grep_out.llm_text.contains("log_line_150"));
    }

    #[test]
    fn truncate_summary_handles_multibyte_utf8() {
        let line = "错误：编译失败🔥".repeat(20);
        let s = truncate_summary(&line, 10);
        assert!(s.ends_with('…'));
    }
}
