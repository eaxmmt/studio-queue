# studio-queue

A Rust library and standalone MCP stdio proxy that coordinates multiple AI agents sharing Roblox Studio.

## Features

- **Strict FIFO playtest queue** per `studio_id` with OS file locking (`std::fs::File::lock()`), atomic state writes, and retry-grace reservation when a wait times out.
- **Non-blocking bypass** for read-only and metadata tools (`script_read`, `script_grep`, `get_best_practices`, `list_roblox_studios`, etc.).
- **Atomic `playtest` tool** injected into `tools/list` that starts Play mode, runs steps (`luau`, `wait`, `screenshot`, `console`, `keyboard`, `mouse`, `navigate`), filters/deduplicates console output while preserving Luau stack traces, preserves screenshot images, and always stops Play mode on error or cancellation.
- **Edit protection**: atomically tracks active edits, waits for other agents' in-flight edits to settle before starting Play mode, blocks other agents from stopping an active playtest, and surfaces a concise notice of recent edits by other agents.
- **Self-healing**: cleans up dead PIDs, stops Play mode on graceful proxy shutdown, auto-stops idle manual Play holders when another agent is waiting, and detects manual stops in Studio via `get_studio_state`.
- **Embeddable Rust library** for desktop apps like **Roade** to inspect and control queues (`inspect`, `list_studios`, `promote_waiter`, `remove_waiter`, `force_clear_holder`).

## Build & Install

Requires Rust 1.89+ (uses `std::fs::File::lock()`).

```bash
cargo build --release
# Or install directly from GitHub:
cargo install --git https://github.com/eaxmmt/studio-queue
```

Point your MCP client's Roblox Studio server command at `target/release/studio-queue` (or `studio-queue.exe` on Windows).

## Embedding as a Rust Library (Roade)

Add `studio-queue` to your `Cargo.toml`:

```toml
[dependencies]
studio-queue = { git = "https://github.com/eaxmmt/studio-queue" }
```

Inspect and control queues from UI/host code, or launch the proxy in-process with explicit options:

```rust
use studio_queue::{ProxyOptions, QueueConfig, StudioQueue, run_proxy_with_options};

// Inspect / manage queues from Roade
let queue = StudioQueue::new(QueueConfig::default());
for state in queue.list_studios()? {
    println!("{}: holder={:?}, waiters={}", state.studio_id, state.holder, state.waiters.len());
}
queue.promote_waiter("studio-1", "agent-b")?;
queue.remove_waiter("studio-1", "agent-c")?;
queue.force_clear_holder("studio-1")?;

// Or run the MCP proxy directly without mutating env vars
let options = ProxyOptions {
    owner_id: Some("thread-42".into()),
    ..Default::default()
};
let _exit_code = run_proxy_with_options(QueueConfig::default(), options).await?;
```

## CLI

```bash
studio-queue [proxy]                                 # Run MCP stdio proxy (default)
studio-queue status [--studio <id>] [--json]         # Inspect queue state once
studio-queue watch [--studio <id>] [--interval <ms>] # Live-updating terminal queue view
studio-queue clear [--studio <id>]                   # Force-clear active holder lock(s)
studio-queue doctor                                  # Check Roblox MCP setup & live handshake
```

## Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `STUDIO_QUEUE_DIR` | `%LOCALAPPDATA%\Roblox\studio-queue` (Win) / `~/Library/Application Support/studio-queue` (macOS) / `~/.local/state/studio-queue` (Linux) | Directory for per-studio lock and state files |
| `STUDIO_QUEUE_OWNER` | Proxy PID | Human-readable owner/agent label shown in queue status and UI |
| `STUDIO_QUEUE_CHILD_CMD` | Platform Roblox Studio MCP binary | Override upstream MCP command |
| `STUDIO_QUEUE_CHILD_ARGS` | *(empty)* | Upstream args (JSON array or space-separated) |
| `STUDIO_LOCK_CHILD` | *(unset)* | Backwards-compatible Node script override (`node <path>`) |
| `STUDIO_QUEUE_WAIT_MS` | `240000` | Max wait before returning a retryable busy error |
| `STUDIO_QUEUE_MAX_HOLD_MS` | `600000` | Hard cap on any play hold |
| `STUDIO_QUEUE_IDLE_HOLD_MS` | `60000` | Auto-stop idle manual Play holder when another agent waits |
| `STUDIO_QUEUE_EDIT_SETTLE_MS` | `5000` | Settle delay after another agent finishes an edit |
| `STUDIO_QUEUE_MAX_EDIT_WAIT_MS` | `30000` | Cap on waiting for edits to settle |
| `STUDIO_QUEUE_RETRY_GRACE_MS` | `90000` | Duration a timed-out waiter keeps its original FIFO slot |
| `STUDIO_QUEUE_PROBE_INTERVAL_MS` | `10000` | Minimum interval between `get_studio_state` manual-stop probes |
| `STUDIO_QUEUE_WAITER_STALE_MS` | `15000` | Timeout for unresponsive active waiters |

---

`studio-queue` is built to power **Roade**, an agentic development environment for building Roblox games with AI.
