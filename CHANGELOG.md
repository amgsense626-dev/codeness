# Changelog

All notable changes to CodeNess Rust will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### 2026-12-09 round-7 hardening (eight-dimension review)

- Right-click paste no longer submits: when the clipboard snapshot matcher
  cannot own a native paste burst (locked clipboard, single-line clipboard,
  wire-format drift), the already-queued burst is grouped into one editable
  paste instead of leaking its CR records to crossterm as Enter/Submit.
  Fragmented paste tails (matcher recovering a prefix) fail closed the same
  way for any run carrying a newline. Ordinary typing, lone Enter keys, and
  chords are never grouped.
- Streamed assistant/reasoning text repaints coalesce to at most one band
  repaint per 40 ms on the production `report_turn_event` path; held-back
  deltas merge and flush ahead of any non-text event and on the 50 ms busy
  tick. Direct `LiveBand::apply` callers keep byte-identical behaviour.
- The public (`USER_TYPE != ant`) doing-tasks prompt section now carries the
  verify-before-reporting-completion and faithful-reporting bullets that
  were previously internal-only; golden prompt cases and wire hashes were
  regenerated for the nine affected cases.
- Unknown OpenAI-compatible models now start from the reasoning-capable
  32k output allowance regardless of effort instead of 8192 (which reasoning
  alone routinely exhausts); a gateway rejection still lowers and caches a
  smaller ceiling via the existing retry ladder.
- WebFetch/WebSearch honour cancellation: both run on a detached worker
  polled at 25 ms, so Esc (and subagent tool timeouts, which flip the same
  flag) abandon the call instead of waiting out the 60 s/30 s client
  timeouts.
- Chrome native host no longer deadlocks `stop()`: stdout writes moved to a
  dedicated writer thread behind a bounded queue (`try_send`, drop frame
  when full). The `HostCore` lock is never held across a stdout write, and
  `stop()` drains the writer with a bounded wait before detaching it.
- The panic hook's terminal restore now runs only on the thread that armed
  it (caught worker/subagent panics no longer tear down the live TUI), and
  the restore sequence gained the alt-screen exit, SGR reset and autowrap
  restore legs so an owner-thread panic cannot strand the shell inside the
  alternate screen.
- Toolchain pinned via `rust-toolchain.toml` (1.100.1, the verified build
  compiler); `scripts/setup.bat` now fails below the 1.98 MSRV instead of
  only printing a warning, and installs the pinned toolchain instead of
  floating `stable`.
- Disk layout unified: `.cargo/config.toml` points Cargo at one shared
  sibling cache (`E:\claudex\cargo-target-codeness` in the canonical
  layout), and `scripts/disk.ps1` reports cache sizes, prunes the legacy
  repo-local `target\`, sweeps stale codeness temp dirs, and can guard
  free space before builds.
- `.gitignore`: removed the global `*.json` ignore (new JSON fixtures were
  silently swallowed) and added `.env*`, key-material, `artifacts/`,
  `release-notes.md`, `lcov.info` and `proptest-regressions/` rules.

### 2026-12-08 input and output integrity
- Anthropic-family requests translate `xhigh` to the model's declared `max`
  capability or otherwise `high`, without changing Chat/Responses encoding.
- Native input handles a late CRLF tail independently of current clipboard
  availability and recognizes a subsequent non-newline-leading paste in the
  same poll. When the snapshot matcher cannot own a right-click paste burst
  (locked clipboard, single-line clipboard, wire-format drift), the queued
  burst is grouped into one editable paste instead of leaking its CR records
  as Submit keys, so right-click paste never sends without a distinct Enter.
  Legacy console records still cannot distinguish a hand-typed Enter inside
  the same burst from a pasted newline; that ambiguity stays with the draft.
- An owned unmodified right-button press in a focused local Windows composer
  with active mouse capture inserts clipboard text through the editable paste
  path, including while a turn runs; it does not submit the prompt. SSH, lost
  focus, modals, disabled capture and disabled clicks cannot claim that path.
  Modal handoff also waits for an already-stopping busy input reader to join.
  Terminal hosts that bypass mouse delivery remain outside this guarantee.
- Foreground shell capture refuses before running a command if its output
  sink cannot be created. Write/flush failures and persistence caps retain
  available evidence with an explicit incomplete-output notice and actual
  saved byte counts, including after either tool-result offload stage.
- Source release publishing depends on a Windows build and smoke check of the
  exact source ZIP artifact being published. Explicit release assets contain
  only that verified source archive and its SHA-256 sidecar, not executables.
- Main Responses requests retain opaque native reasoning separately from public
  summaries, bind replay to the effective endpoint/model, and refuse missing
  replay state or conflicting managed-input overrides. Gateways must support
  `store:false` and `reasoning.encrypted_content`; no silent lossy fallback.
- Text-only main turns use the same rich-history transport as image turns,
  including when tools are disabled. Provider usage is retained locally without
  counting the request twice in global accounting.
- Streaming requests accept a gateway's explicit JSON response on the first
  request instead of discarding it as empty SSE and posting again. Responses
  tool ordering follows canonical output indices for both JSON and SSE.
- Native JSONL mirrors stamp system roles explicitly and restore the flat and
  rich tracks together. Untagged legacy user text is never guessed to be a
  system prompt; an ambiguous native transcript still fails closed.
- Explicit system-prompt replacement on resume updates flat, rich and saved
  history together after checked replay and cancellation checks. It uses the
  loaded session rather than a previous chat's registry and preserves native
  items, tool results and their order instead of rebuilding them from text.
- Descriptionless file suggestions use the available terminal row instead of
  reserving an empty description column; described commands keep two columns.

### 2026-12-05 MCP tool-name collision resolution
- Two MCP servers whose config keys normalize onto the same public prefix
  (`my.srv` / `my_srv`) and expose a same-named tool no longer leave one tool
  unreachable. The new `--mcp-tool-prefix <always|auto|never>` flag (Rust-native,
  hidden from `--help`, default `auto`) keeps the first server under the bare
  `mcp__my_srv__shared` name and advertises each later server's colliding tool
  under a unique qualifier (`mcp__my_srv_2__shared`); non-colliding tools and
  single-server sessions keep their byte-identical legacy
  `mcp__{server}__{tool}` names. `never` restores the historical first-wins
  drop; `always` qualifies every tool of a shared-prefix server. A one-time
  stderr banner names the qualified tools, and dispatch resolves a qualified
  name back to its server and native tool.

### 2026-12-03 autonomous iteration round 1
- TUI: diff rows measure emoji/ZWJ clusters with the shared width rule (no
  overflow on `🚀`/`👩‍💻`), `/diff` file rows keep their stats on one row at
  24–40 columns, and the permissions dialog clips long rule and typed values
  instead of wrapping them off-pane.
- Models and effort: the standard OpenAI Chat/Responses wires map `max` to
  `high` (both enums stop at `high`; a literal `max` failed every turn), the
  busy-effort chip previews numeric session levels, and the wire path is
  covered by a loopback capture probe.
- Agent loop: token limits are per response rather than cumulative
  (production subagents were killed at 16k cumulative output); a tool-call cap
  answers the remaining batch and ends cleanly instead of leaving unpaired
  `tool_use`; duplicate streamed tool ids execute once; `agents create
  --force` creates the file.
- Sessions: appended legacy mirrors keep timestamps above the surviving tail
  (resume no longer silently drops appended turns); oversized-record
  diagnostics report real byte counts; context buckets saturate.
- Transport: a hostile `Retry-After` saturates and is capped instead of
  panicking or wrapping, oversized directives are honored up to the cap, and
  the worker-state uploader gives up after a bounded wait.
- Permissions: deny/ask rules match commands containing quotes, `~`, `&`, or
  non-ASCII (previously inert and therefore allowed); `>(cmd)` process
  substitution is detected; `..` escapes through not-yet-existing paths are
  resolved and refused; UTF-16/OEM shell output is decoded; `Grep`/`Glob`
  honor `--add-dir`.

### 2026-12 continuous hardening iteration
- TUI: the busy turn keeps the composer live (draft plus queued prompts),
  `Esc`/`Ctrl+C` cancel only the in-flight request, the effort chip shows the
  sent and pending request separately, and the inline preview/transcript
  supports read, find, expand, and resize without stealing the editor row.
- Models and effort: capability tiers and opaque deployment IDs are resolved
  against provider policy, environment effort overrides mask the session
  preference, thinking budgets are capability-checked and rebuilt after an
  output-cap retry, and the reported effort comes from the final wire fields.
- Safety: agent worktrees fail closed on dirty/ahead/unprovable state and are
  cleaned through panic and background-settlement paths; remote transports,
  background jobs, cron, MCP frames, plugin bundles, and skill paths have
  explicit size, timeout, trust, and retention bounds.
- Credentials: `oauth.json` and `github_token.json` use a current-user DPAPI
  envelope plus a hardened DACL, OAuth refresh uses an in-process single-flight
  and an `oauth.refresh.lock` cross-process lock, and diagnostics still report
  sources without values. The MCP OAuth/IDP store remains plaintext.

### Added
- Capability-tier model selection (`fast` / `balance` / `quality`) through `modelSelection`, `modelTier` (`model_tier`), and explicit `modelAliases`; agent `model` values are opaque deployment IDs, `inherit`, or configured aliases.
- Model metadata catalog (`model_catalog.rs`) with provider-scoped capabilities, context/output/thinking limits, pricing, conservative unknown-model defaults, and an optional replaceable table. Known IDs use prefix plus recognised version/provider suffix matching; unknown IDs never inherit a family from a substring.
- Shared atomic writer (`fs_atomic.rs`) for settings, plugin state, and task-store documents. It writes a sibling temp file, fsyncs, optionally applies an ACL, and commits with `tempfile::persist`, so a failed commit leaves the previous document intact.
- Session index sidecar (`.sessions-index.json`) for `list`, `latest`, and `search`. Entries are validated by schema version, size, mtime, and content hash; a warm index lists many sessions without reading their bodies.
- In-process OAuth refresh single-flight keyed by config directory, plus an `oauth.refresh.lock` file around the exchange-and-persist window. Concurrent 401 refreshes queue, re-read storage, adopt another caller's token, and otherwise perform exactly one token POST.
- Error-log sink groundwork: a 100-entry in-memory ring, a bounded pre-sink event queue with eviction count, a turn-scoped watermark, and an append-only JSONL file sink at the config directory's `error.log`.
- Keyboard-accessible bypass mode in the `Shift+Tab` permission cycle for local sessions, still subject to policy and remote-session restrictions.
- Semantic diff colouring, surface contrast separation, and an extended theme resolver in the TUI.
- Agent resource limits (turns, tokens, duration, tool timeout) and bounded diagnostics retention.

### Changed
- TUI busy turns now keep the composer live on Windows: typing edits a draft,
  `Enter` queues the next prompt, and `Esc`/`Ctrl+C` cancel only the in-flight
  request while preserving the draft and queue. The status row shows the next
  request's effort without relabelling the request already sent; the effort
  chip degrades from the full label to the level and then to its symbol.
- MCP runtime discovery and execution cover stdio, HTTP, SSE, and WebSocket
  servers (including IDE SSE/WS and claude.ai proxy entries) with the shared
  OAuth/IDP flow. The Rust-only explicit-config helpers remain stdio-oriented.
- Worktree isolation is guarded through early returns, panics, launch failures,
  and background settlement. Clean trees are removed; dirty or ahead trees are
  kept and reported; cleanup failures are surfaced rather than disguised as an
  intentional keep.
- Agent `model` values are opaque deployment references; `modelTier` is the capability selector. Legacy family names are no longer rewritten for agent definitions. Child selection is: call selectors → run override → agent definition → `CLAUDE_CODE_SUBAGENT_MODEL` → parent; an unmapped tier inherits the parent and a cross-provider mapping is refused.
- Effort resolves in one documented order: `CLAUDE_CODE_EFFORT_LEVEL` → the current in-process choice (`/effort` over `--effort`, then agent `effort`, then `--thinking enabled` implied `high`) → saved `effortLevel`/disabled setting → provider default. `auto`/`unset` in the environment masks the session preference.
- TUI first pass: the same prompt marker and bottom rule during a busy turn, permission cycling without interrupting a reply, live cancellation with `Esc`/`Ctrl+C`, `/effort` and `/model` pickers, transcript/read/find/expand flows, and extended theme handling. The second TUI pass is not complete; account catalogs and some remaining interactive pickers are still migration work.
- Busy-turn composer uses the same prompt marker and keeps its bottom rule while a draft is present.
- Thinking/effort resolution now respects provider capabilities, advertises ignored budgets, and degrades safely at budget boundaries.
- Windows credential files for custom API keys and OAuth sidecars inherit the hardened DACL used by `oauth.json`.
- File-history backups and factory reset now clean snapshots and backups; snapshot eviction is bounded and reference-safe.
- Remote transport reads and retries observe idle timeouts, cancellation, and frame-size limits.

### Fixed
- Thinking effort now resolves through one budget-selection rule shared by the adapter and `EffortReport`: explicit request budgets outrank `MAX_THINKING_TOKENS` (including `=0`), adaptive mode cannot resurrect a discarded budget, and report labels are derived from the final wire fields.
- `max_tokens` context-overflow retries rebuild generated thinking budgets against the lowered ceiling instead of treating the previous wire clamp as fixed.
- Effort settings are kept honest across model capability gates: unsupported levels are omitted and reported as unavailable rather than shown as sent. Gateway rejection cache clearing is now scoped so a model swap only invalidates the previous model's entry.
- Same-process subagent resume after completion (terminal state is released while diagnostics are retained).
- Post-run hook or worktree-cleanup failures no longer discard a completed subagent report.
- Session checkpoint IDs are unique across rewinds.
- MCP `resources/list` omits an empty `params` object, matching the legacy wire.
- `--effort max` / thinking budgets and provider-specific effort fields stay consistent between the status line and the request body.

### Security
- Windows credential writes for `oauth.json` and `github_token.json` use a
  current-user DPAPI envelope and re-apply a hardened file DACL after the atomic
  commit; a failed `icacls` step returns an explicit warning instead of
  claiming protection. Imported provider credentials keep the same DACL step.
- MCP startup and tool execution enforce bounded frames, request/connection and
  tool timeouts, workspace trust for project servers and `headersHelper`, and
  first-wins tool-name collision handling.
- Plugin component paths and `.mcpb`/`.dxt` archives reject path and symlink
  escapes and oversized inputs; extraction applies per-file, total-size,
  entry-count, and compression-ratio limits. Skill-relative references reject
  absolute/drive paths, `..`, colons, and empty segments.
- Persistent documents (settings, plugin state, task store) share one atomic commit path; a failed commit never deletes the previous file.
- OAuth refresh callers collapse to a single exchange in-process, and a cross-process `oauth.refresh.lock` serializes the exchange/persist window; if the advisory lock is unavailable, the CAS re-read and 401 retry path remain the fallback.
- Credential files keep the hardened Windows DACL, and diagnostics continue to report credential sources without printing secret values.

### Known Limitations
- Three timing-sensitive tests are known to be flaky when the whole suite runs with default parallelism: the session-index warm-list timing check, the MCP `headersHelper` deadline check, and the MCP loopback OAuth flow/reconnect check. They pass with `--test-threads=1` or in their module's serial lock; see [CONTRIBUTING.md](CONTRIBUTING.md#clean-windows-test-environment).
- The TUI second pass is incomplete (account catalogs and some interactive pickers).
- The cross-process OAuth refresh lock is advisory: an unsupported filesystem, permission failure, or 20-second wait timeout degrades to the storage re-read, CAS-before-write, and 401 retry path.
- The model catalog is built-in; unknown IDs use conservative provider defaults or the owning module's legacy fallback rather than being inferred from their spelling.
- The MCP OAuth/IDP store remains a separate plaintext JSON file; it does not use
  the DPAPI envelope or the hardened ACL writer used by `oauth.json`.

### Documentation
- Corrected stale `tty_modules/` and root `mcp.rs` references and implicit
  `bun run legacy:dev` claims. `rust/tty.rs` is the real UI root; focused
  modules live in `rust/tty/`, tools in `rust/tools/`, and MCP in `rust/mcp/`.
- Documented TUI layout and effort status, provider/model/effort resolution,
  agent worktree and lifecycle safety, transport bounds, credential/ACL
  behavior, plugin/skill/MCP hardening, and background job limits.
- Documented the current build/test/launcher flow: `bin/codeness.cjs`, the Node
  launcher suite, the `python`-on-PATH fixture requirement, and
  `CODENESS_BINARY`/target-directory handling.
- Updated the GitHub upload runbook for the tracked `bin/codeness.cjs` launcher,
  the complete tracked Markdown set, ignored binaries/targets, and the stray
  `$null` artifact.
- Added ARCHITECTURE.md with system design documentation
- Added CONTRIBUTING.md with development guidelines
- Added comprehensive CHANGELOG.md
- Updated README with capability-tier models, effort precedence, bypass/TUI behavior, and clean-environment testing.

## [0.1.0] - 2024-11-28

Initial Rust implementation of CodeNess CLI. This release represents the migration foundation with core functionality ported from the TypeScript codebase.

### Added

#### Core Features
- Rust-native CLI with clap argument parsing
- Support for Anthropic Messages API and OpenAI-compatible endpoints
- Interactive REPL with multi-turn conversations
- Single-request mode (`-p` flag) with stdin support
- Session management (create, resume, fork, rewind, export)
- Configuration resolution from files, environment variables, and CLI arguments
- Bearer token authentication (OAuth PKCE flow)
- API key authentication (Anthropic, OpenAI)

#### Session Management
- Versioned JSON session format (non-JSONL)
- Session operations: `--continue`, `--resume`, `--fork-session`, `--rewind-to`
- One-way migration from legacy JSONL sessions (`--migrate-session`)
- File locking for concurrent access safety
- Session metadata: ID, title, parent lineage, working directory
- Commands: `codeness session list`, `codeness session search`, `codeness session show`

#### Tools
- File operations: `Read`, `Write`, `Edit`, `Glob`
- Content search: `Grep` with regex support
- Process execution: `Bash` with security analysis
- Subagent spawning: `Agent` tool
- Plan mode: `EnterPlanMode`, `ExitPlanMode`
- Background tasks: `TaskOutput`, `TaskStop`, `CronCreate`, `CronDelete`, `CronList`
- User interaction: `AskUserQuestion`

#### MCP Integration
- stdio transport for MCP servers (child processes)
- Server discovery from `.mcp.json`, plugin manifests, explicit config
- Tool list fetching and invocation (JSON-RPC 2.0)
- Prompt and resource discovery
- Commands: `codeness mcp add/list/get/remove/prompts/resources`

#### Permission System
- Permission modes: `default`, `acceptEdits`, `bypassPermissions`, `dontAsk`, `plan`
- Path validation with working directory sandboxing
- Bash command security analysis
- Destructive operation detection
- PowerShell security analysis (Windows-specific)

#### Terminal UI
- Interactive REPL with multi-line input
- External editor integration (EDITOR environment variable)
- History navigation
- Model picker (Alt+P)
- Progress rendering during streaming responses
- OSC-52 clipboard integration (`/copy`)

#### Background Jobs
- Detached request execution
- Commands: `codeness ps`, `codeness logs`, `codeness attach`, `codeness kill`
- Persistent job tracking
- Log file management

#### Git Integration
- Repository state detection (branch, HEAD, remotes)
- Worktree management: `codeness worktree create/remove`
- Safe Git boundaries (no arbitrary directory deletion)
- Interactive `/diff` command for working tree status

#### Slash Commands
- `/clear` - Start new conversation
- `/exit` - Quit REPL
- `/model` - Switch active model
- `/compact` - Compress session history
- `/skills` - List available prompt skills
- `/init` - Generate/improve CLAUDE.md
- `/review` - Pull request review prompt
- `/security-review` - Security-focused review
- `/plan` - Enter read-only planning mode
- `/branch` - Fork session to new lineage
- `/files` - List files in session context
- `/memory` - List instruction files
- `/hooks` - List configured hooks
- `/diff` - Show Git working tree status
- `/export` - Export session
- `/rename` - Rename session
- `/tag` - Tag session
- `/rewind` - Rewind message history
- `/copy` - Copy response to clipboard
- `/doctor` - Runtime diagnostics
- `/agents` - List agent definitions
- `/release-notes` - View changelog

#### Plugins
- Local plugin discovery (project and user directories)
- Remote plugin sources: GitHub, Git, npm, pip
- Prompt-only plugin loading
- Bundle format: `.mcpb` / `.dxt` (DEFLATE-compressed)
- Marketplace manifests
- Commands: `codeness plugin list/add/remove/update`

#### Hooks
- Command hooks (shell commands)
- HTTP hooks (POST requests)
- Events: `before_request`, `after_response`, `tool_call`, `tool_result`
- Configuration via `hooks/hooks.json`

#### Remote Connectivity
- WebSocket direct connect (`codeness server connect`)
- Remote control client (`codeness remote-control connect`)
- Bearer token authentication for remote sessions
- TLS enforcement for non-loopback endpoints

#### Output Formats
- `text` - Plain text (default)
- `json` - Structured result envelope
- `stream-json` - NDJSON event stream

#### Configuration
- Config directory: `~/.codeness/` (Windows: `%USERPROFILE%\.codeness\`)
- Config file: `config.json` with API format, base URL, model, max tokens
- Environment variables: `CODENESS_*`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`
- Legacy Doge config read-through (read-only, `~/.doge/`)
- Commands: `codeness config show`, `codeness config path`

#### Developer Tools
- `codeness doctor --details` - Environment diagnostics
- `codeness auth status` - Credential source inspection
- `codeness completion bash|zsh|fish|powershell` - Shell completion scripts
- `--dump-system-prompt` - Offline system prompt preview

#### Authentication
- API keys from environment variables
- Bearer tokens from OAuth PKCE flow (`codeness auth login`)
- Refresh token exchange (`codeness auth login --refresh-token`)
- Token storage in credential file (separate from config)
- Commands: `codeness auth status`, `codeness auth login`, `codeness auth logout`

### Changed
- **Breaking**: Windows-only build (enforced at compile time)
- **Breaking**: Rust-native session format (not compatible with legacy JSONL without migration)
- **Breaking**: Separate config directory (`~/.codeness/` vs `~/.doge/`)
- Default package scripts now use Rust binary (`bun run dev`, `bun run start`)

### Fixed
- Session corruption on SIGINT during write (atomic file operations)
- Race conditions in concurrent session access (file locking)
- Path traversal vulnerabilities in file tools (validation)

### Security
- TLS enforcement for remote API endpoints (HTTP allowed for localhost only)
- Credential isolation (never logged or included in diagnostics)
- Sandbox enforcement for file operations
- Bash command injection prevention
- PowerShell constrained language mode validation

### Performance
- HTTP/2 connection pooling via reqwest
- Rustls for TLS (no OpenSSL dependency)
- Streaming SSE parsing (no full response buffering)
- Lazy session loading (messages loaded on-demand)
- Atomic writes with tempfile → rename

### Known Limitations
- **Platform**: Windows only (macOS/Linux builds fail at compile time)
- **TUI**: Some interactive pickers not yet ported (model picker uses production implementation)
- **Plugins at 0.1.0**: Prompt-only; the current Unreleased tree also loads
  commands, hooks and MCP declarations, but not native components
- **Hooks at 0.1.0**: Command/HTTP only; the current Unreleased tree also runs
  prompt and agent hooks through the model-hook transport
- **MCP at 0.1.0**: stdio only; the current Unreleased tree adds HTTP, SSE,
  WebSocket, IDE and claude.ai proxy transports
- **Remote Control**: Headless WebSocket only (full bidirectional not ported)
- **Legacy Sessions**: Read-only migration available (`--migrate-session`), no auto-fallback
- **Slash Commands at 0.1.0**: `/insights`, `/commit`, `/commit-push-pr`,
  `/cost`, `/stats`, and `/usage` were unavailable; the current Unreleased tree
  has handlers for them

### Migration Notes

#### From Legacy TypeScript
- **Config Directory**: `~/.doge/` → `~/.codeness/`
- **Session Format**: JSONL → versioned JSON (use `--migrate-session` for one-way import)
- **API Keys**: Now read from `CODENESS_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`
- **Legacy Compatibility**: Rust can read legacy Doge config (read-only, no writes)
- **Legacy Runtime**: No runnable Bun fallback exists in this checkout; `src/`
  remains reference material

#### Coexistence
- Rust binary and the historical TypeScript sources can coexist; the Bun entry
  points are not runnable in this checkout
- Separate data directories (no conflicts)
- Legacy config read-through enabled by default
- Use `CODENESS_CONFIG_DIR` to fully isolate Rust configuration

### Dependencies
- Rust 1.98+ required
- Core: `clap`, `serde`, `serde_json`, `anyhow`, `tokio`
- HTTP: `reqwest`, `tungstenite`, `eventsource-stream`
- TUI: `ratatui`, `crossterm`
- Tools: `walkdir`, `glob`, `regex`, `globset`
- Security: `sha2`, `base64`, `jsonschema`
- Concurrency: `fs4` (file locking), `tempfile` (atomic writes)

### Documentation
- README.md updated with Rust usage
- Build instructions for Windows
- Configuration guide
- Command reference
- Migration guide

---

## Version History

### [0.1.0] - 2024-11-28
Initial Rust implementation

---

**Note**: Version 0.1.0 represents the migration foundation. Many features from the TypeScript codebase are ported, but some remain in TypeScript. See "Known Limitations" for the current boundary between Rust-native and TypeScript-retained functionality.
