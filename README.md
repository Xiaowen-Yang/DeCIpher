# DeCIpher

```
     /\_/\
    ( •ᴥ• )   DeCIpher v0.1.5
```

A mission-driven local execution agent written in Rust. Give it a goal — it plans, executes, verifies, and adapts until the job is done.

---

## Quick Start (from source)

### Step 1: Install Rust

DeCIpher is a pure Rust workspace. Check if you already have Rust installed:

```bash
rustc --version
```

If it prints a version number, skip to Step 2. Otherwise, install it with [rustup](https://rustup.rs):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

When prompted, choose the default installation (press Enter), then restart your terminal so `cargo` is available.

### Step 2: Clone and build

```bash
git clone https://github.com/Xiaowen-Yang/DeCIpher.git
cd DeCIpher
cargo build --release --bin decipher --bin decipher-tui
```

Or install directly into your `$PATH` (`~/.cargo/bin`):

```bash
cargo install --path crates/cli
```

### Step 3: Configure an AI provider

Set your provider and API key (stored in `~/.decipher/config.json`):

```bash
# For Anthropic:
decipher setting set provider anthropic
decipher setting set api-key sk-ant-YOUR_KEY_HERE

# For OpenAI:
decipher setting set provider openai
decipher setting set model gpt-4o
decipher setting set api-key sk-YOUR_KEY_HERE

# Custom OpenAI-compatible endpoint (DeepSeek, Ollama, vLLM, etc.):
decipher setting set provider custom
decipher setting set base-url https://your-api.com/v1/chat/completions
decipher setting set model your-model
decipher setting set api-key your-key
```

You can also configure via environment variables (`DECIPHER_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `DECIPHER_MODEL`, `DECIPHER_BASE_URL`, `DECIPHER_PROVIDER`).

### Step 4: Run DeCIpher

```bash
# Interactive TUI mode
decipher

# Interactive TUI starting in plan mode
decipher --plan

# Non-interactive headless execution
decipher exec "Fix this Docker build failure"
decipher exec "Run unit tests and summarize failures" --output-format json
```

*(If running from the build directory without `cargo install`, use `./target/release/decipher` or `./target/release/decipher-tui`.)*

---

## Updating

```bash
git pull
cargo build --release --bin decipher --bin decipher-tui
```

---

## Usage

### CLI Commands

| Command | Description |
|---------|-------------|
| `decipher` | Start interactive TUI mode |
| `decipher --plan` | Start interactive TUI in plan mode |
| `decipher exec <task>` | Run a mission non-interactively (`--output-format text\|json`, `--quiet`) |
| `decipher setting show` | Print current configuration (API key masked) |
| `decipher setting set <key> <value>` | Update a config key (`provider`, `model`, `base_url`, `api_key`, `policy_mode`, etc.) |
| `decipher setting reset` | Reset `~/.decipher/config.json` to defaults |
| `decipher --help` | Show CLI usage |
| `decipher --version` | Show version |

### Interactive Mode

```
    /\_/\
   ( •ᴥ• )  DeCIpher v0.1.5

  provider   anthropic
  model      claude-sonnet-4-6
  directory  ~/my-project
  api key    ● configured

  Type a mission, paste a path, or /help for commands.

│ ❯ Fix this Docker build failure

┌ MISSION ────────────────────────────────────────────────
  ✓ exec_command — Inspect workspace (1.2s)
  ✓ read_file — Read Dockerfile (0.1s)
  ✓ apply_patch — Fix COPY path (0.1s)
  ✓ exec_command — Rebuild Docker image (8.4s)
────────────────────────────────────────────────
  [RESULT]
  Outcome:     PASS (9.8s)
  Turns:       4
  Summary:     Fixed COPY path and rebuilt successfully.
────────────────────────────────────────────────
```

### Keyboard Shortcuts

| Key | Action |
|-----|--------|
| `Enter` | Submit input |
| `Shift+Enter` | Insert newline (multi-line input) |
| `/` | Open command palette |
| `Ctrl+C` | Interrupt agent / quit |
| `Ctrl+D` | Quit (on empty input) |
| `Ctrl+A` / `Ctrl+E` | Jump to start / end of line |
| `Ctrl+K` / `Ctrl+U` | Kill to end / start of line |
| `Ctrl+W` | Kill word backward |
| `Ctrl+Y` | Yank (paste killed text) |
| `Alt+Left` / `Alt+Right` | Word-by-word cursor movement |
| `Up` / `Down` | Input history navigation |

### Slash Commands

| Command | Description |
|---------|-------------|
| `/model [name]` | Show or switch active model |
| `/sessions` | List recorded sessions |
| `/resume [id]` | Resume a previous session |
| `/memory [list\|add\|clear]` | Manage persistent workspace memories |
| `/skills` | List loaded skills (`~/.decipher/skills/`, `.decipher/skills/`) |
| `/mcp` | Show configured MCP servers and tools (`~/.decipher/mcp.json`) |
| `/hooks` | Show configured lifecycle hooks (`~/.decipher/hooks.json`) |
| `/init` | Generate project instruction template |
| `/export [path]` | Export session transcript |
| `/clear` | Clear chat view |
| `/copy` | Copy last output to clipboard |

---

## Architecture

DeCIpher runs as a single Rust async process (Tokio) with zero external runtime dependencies:

```text
decipher / decipher-tui (crates/cli)
  ├── TUI Frontend (crates/tui + crates/markdown + crates/clipboard)
  │     ratatui Fixed inline viewport (native scrollback, no alternate screen)
  │     communicates in-process over tokio::mpsc (crates/protocol)
  │
  ├── Agent Runtime (crates/runtime)
  │     Streaming tool-use loop, context compaction, subagents,
  │     shell hooks, skills, instructions, git context, output parser
  │
  ├── Tools & MCP (crates/tools + crates/mcp)
  │     Filesystem, patch, search, shell exec, read-only kubectl,
  │     subagent spawning, and external MCP stdio tool servers
  │
  ├── Policy Engine (crates/policy)
  │     Risk classification (read/write/exec/destructive) & approval modes
  │
  ├── Providers (crates/providers + crates/mock-provider)
  │     Anthropic & OpenAI-compatible SSE streaming + offline mock provider
  │
  └── Session Store (crates/session-store)
        Append-only JSONL session logs, index, and workspace memory store
```

## Tech Stack

- **Language & Runtime**: Rust (2021 edition) + Tokio async runtime
- **TUI**: `ratatui` + `crossterm` (inline fixed viewport, native terminal scrollback)
- **Markdown & Diff**: `pulldown-cmark` + `syntect`
- **LLM API**: `reqwest` streaming SSE (Anthropic, OpenAI, and custom OpenAI-compatible endpoints)
- **Extensibility**: MCP stdio JSON-RPC client, Shell Hooks, Markdown Skills
- **Tests**: `cargo test --workspace` (unit + integration + mock-provider scenario tests)

## Development

```bash
cargo test --workspace
cargo build --release --bin decipher --bin decipher-tui
```

## License

MIT
