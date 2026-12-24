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


### Blood version

`blood/` holds a port to [Blood](https://github.com/anomalyco/blood) with the same proxy and commands. It is Windows only and builds with Blood 0.0.21:

```bash
cd blood
blood build --release -o studio-queue.exe
```

Both versions use the same state files, so they can run side by side. The integration scenarios and the benchmark can run against either:

```bash
STUDIO_QUEUE_TEST_BIN=<path-to-exe> cargo test --test integration
cargo bench --bench proxy -- --proxy <path-to-exe> --label blood
```

## CLI

```bash
studio-queue [proxy]                                 # Run MCP stdio proxy (default)
studio-queue status [--studio <id>] [--json]         # Inspect queue state once
studio-queue watch [--studio <id>] [--interval <ms>] # Live-updating terminal queue view
studio-queue clear [--studio <id>]                   # Force-clear active holder lock(s)
studio-queue doctor                                  # Check Roblox MCP setup & live handshake
```

### Windows discovery

On Windows, both `proxy` and `doctor` prefer `Roblox/mcp.bat` under `LOCALAPPDATA` when present, and otherwise fall back to the most recently modified `Versions/*/StudioMCP.exe`.

---

`studio-queue` is built to power Lemonade, an agentic development environment for building  games with AI.
