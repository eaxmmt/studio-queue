# studio-queue

An MCP stdio proxy that coordinates multiple AI agents sharing Roblox Studio.

## Features

- **Strict FIFO playtest queue** per `studio_id` with OS file locking, atomic state writes, and retry-grace reservation when a wait times out.
- **Non-blocking bypass** for read-only and metadata tools (`script_read`, `script_grep`, `get_best_practices`, `list_roblox_studios`, etc.).
- **Atomic `playtest` tool** injected into `tools/list` that starts Play mode, runs steps (`luau`, `wait`, `screenshot`, `console`, `keyboard`, `mouse`, `navigate`), filters/deduplicates console output while preserving Luau stack traces, preserves screenshot images, and always stops Play mode on error or cancellation.
- **Edit protection**: atomically tracks active edits, waits for other agents' in-flight edits to settle before starting Play mode, blocks other agents from stopping an active playtest, and surfaces a concise notice of recent edits by other agents.
- **Self-healing**: cleans up dead PIDs, stops Play mode on graceful proxy shutdown, auto-stops idle manual Play holders when another agent is waiting, and detects manual stops in Studio via `get_studio_state`.

## Build

studio-queue is written in [Blood](https://github.com/anomalyco/blood) and runs on Windows. It builds with Blood 0.0.22:

```bash
cd blood
blood build --release -o studio-queue.exe
```

Point your MCP client's Roblox Studio server command at `blood/studio-queue.exe`.

## Test

Unit tests:

```bash
cd blood
blood test
```

End-to-end tests, which run the program built above against a fake Studio:

```bash
cd tests
blood build --release -o test-tools.exe
blood test
```

`test-tools.exe bench` measures the same program.

## CLI

```bash
studio-queue [proxy]                                 # Run MCP stdio proxy (default)
studio-queue status [--studio <id>] [--json]         # Inspect queue state once
studio-queue watch [--studio <id>] [--interval <ms>] # Live-updating terminal queue view
studio-queue watch --json [--interval <ms>]          # Open places and who uses them, for other programs
studio-queue clear [--studio <id>]                   # Force-clear active holder lock(s)
studio-queue doctor                                  # Check Roblox MCP setup & live handshake
```

### Watching from another program

`watch --json` writes a line of JSON each time something changes, with all there is to know in it:

```json
{"studio":"open","places":[{"id":"…","name":"Pizza Tycoon","place_id":"123","file":"","play":{"owner":"agent-A","kind":"playtest","seconds":42},"waiting":[{"owner":"agent-B","tool":"playtest","target":""}],"working":[]}]}
```

- `studio` is `open`, `closed`, `missing` (no MCP server), or `silent`: Studio is open but lists no place, because none is open in it or its MCP server is turned off.
- `owner` is the agent's `STUDIO_QUEUE_OWNER`, or else the process id of its proxy.
- `working` lists edits and other tools that run right now.

### Finding Studio

Both `proxy` and `doctor` prefer `Roblox/mcp.bat` under `LOCALAPPDATA` when present, and otherwise fall back to the most recently modified `Versions/*/StudioMCP.exe`.
