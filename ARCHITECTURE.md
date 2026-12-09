# CodeNess Architecture

## Overview

CodeNess is a Rust CLI for Anthropic Messages and OpenAI-compatible Chat Completions endpoints. This document describes the architecture of the Rust implementation, which is migrating functionality from the original TypeScript codebase.

The checked-in executable is Windows-only: `Cargo.toml` declares a single
`codeness` binary at `rust/main.rs`, and that file emits a compile error on any
other target. The old `src/` tree is reference material, not a second runtime:
the npm legacy entry point is historical and `src/bootstrap-entry.ts` is absent.
The companion library in `rust/lib.rs` exposes leaf modules and the provider
error parsers used by live retries, property tests, and benchmarks. Most core
orchestration still belongs to the binary; `tools` and `permissions` remain
coupled. Local rustdoc is built with `cargo doc`.

## System Architecture

### High-Level Components

```
┌─────────────────────────────────────────────────────────┐
│                     CLI Layer                           │
│  (bootstrap, cli_args, commands, slash commands)        │
└──────────────────┬──────────────────────────────────────┘
                   │
┌──────────────────▼──────────────────────────────────────┐
│                  Request Layer                          │
│  (api, providers, auth, model_runtime)                  │
└──────────────────┬──────────────────────────────────────┘
                   │
┌──────────────────▼──────────────────────────────────────┐
│                  Session Layer                          │
│  (session, session_jsonl, messages, context)            │
└──────────────────┬──────────────────────────────────────┘
                   │
┌──────────────────▼──────────────────────────────────────┐
│                   Tool Layer                            │
│  (tools/*, mcp, hooks, permissions)                     │
└──────────────────┬──────────────────────────────────────┘
                   │
┌──────────────────▼──────────────────────────────────────┐
│                 Output Layer                            │
│  (output, tty, print_io, structured_io)                 │
└─────────────────────────────────────────────────────────┘
```

## Core Modules

### Bootstrap & Entry (`bootstrap.rs`, `main.rs`)

**Purpose**: Entry point classification, early option parsing, and dispatch.

- **Bootstrap Classification**: Determines if the invocation is a fast path (version, help) or requires full initialization
- **Main**: Orchestrates the full request lifecycle
- **Platform**: Windows-only by design (compile-time guard in `rust/main.rs`)

### Configuration (`config.rs`, `doge_config.rs`)

**Purpose**: Settings resolution from environment, files, and CLI arguments.

**Resolution Order**: Settings resolution is field-specific, not one global
ladder. The general model is CLI argument, then the explicit `--settings`
document or selected profile and the matching environment override, then the
merged default config, then legacy Doge read-through. `config.rs` owns the exact
per-field order; provider-family switches (`CLAUDE_CODE_USE_*`), provider base
URL variables, and credential sources each have their own documented rung.

**Key Types**:
- `Config`: Merged runtime configuration
- `Provider`: API endpoint configuration (format, base URL, model, tokens)

### API Layer (`api.rs`, `providers.rs`, `auth.rs`)

**Purpose**: Provider-agnostic HTTP request handling.

**Components**:
- **Provider Abstraction**: Unified interface for Anthropic Messages API and OpenAI Chat Completions
- **Authentication**: API keys, bearer tokens (OAuth), refresh tokens
- **Retry Logic**: Exponential backoff with jitter, 529 overload handling
- **Request Building**: Messages format, system prompts, tool definitions

**Supported Providers**:
- Anthropic (Messages API v1)
- OpenAI-compatible endpoints (Chat Completions and Responses)
- Gemini-compatible requests
- Bedrock and Vertex Anthropic wire variants

**Native Responses state.** Main Responses requests use full-history,
stateless replay: `store:false` and `include:["reasoning.encrypted_content"]`.
Extra-body options cannot replace the managed `input`, enable server storage,
or introduce `previous_response_id`. A typed opaque reasoning item retains the
complete provider object, including unknown fields, and binds it to the actual
endpoint and effective wire model. Resuming on a different route is refused
before dispatch; summary text is not a substitute for replay state.

Completed or tool-bearing native reasoning must carry nonempty encrypted state
before tool execution. Explicit SSE terminal output must reconcile with the
streamed item identities and completed fields, not leave omitted tool calls
behind. Rust-native JSON, main JSONL and private sidechain storage preserve
native items; public SDK messages, child-output mirrors, compact projections
and diagnostics use separate redacted/summary projections. A deployment that
does not implement this stateless contract receives an explicit error rather
than a hostname-selected lossy fallback. These are protocol contracts, not a
claim of measured same-model answer-quality improvement or remote conformance.

Main text-only and image turns share the rich-history transport, even without
tools. The provider turn must complete successfully before its text/history is
committed; provenance checks and usage accounting do not depend on the presence
of an image. Auxiliary text-only helpers retain their existing transport.

A streaming request whose response declares `application/json` or an
application `+json` media type consumes that first JSON body directly. It is not
an empty SSE attempt and must not trigger a duplicate fallback request. JSON
and SSE Responses turns share canonical output-index ordering and the same
native-state validation before completed tool calls are emitted.

Native JSONL mirrors retain legacy-compatible user entry envelopes while
recording system messages with an explicit `codenessRole:"system"` marker and
supported `codenessApiFormat`. Import validates that this marker belongs to a
nonempty text-only user entry, then restores both history tracks as system.
Untagged old user entries are never promoted by matching their text to a prompt.
An ambiguous old native transcript can still be refused by strict alignment;
the marker is not a heuristic repair for historical files.

Explicit system-prompt replacement prepares the caller's flat history,
registry rich history and optional Session tracks together. A loaded Session
is the source of truth, not a stale registry from the previous chat; the caller
must still match its complete saved flat history. Only text-only system rows
may be replaced. Existing native checked replay remains strict, and non-system
tool/media/signed/native state must survive exactly and in order. Existing
pure-text reconciliation and the narrowly bound Openai unsigned-reasoning-only
fallback retain their prior compatibility. Cancellation is checked again after
preparation, before history assignments. This is not an all-registry rollback:
the pre-existing restored-state and skill-invalidation side effects remain.

**Owned right-click input.** Local Windows idle/busy text composers convert only
their already-read, unmodified right-button-down event into the existing
editable Paste path. The conversion requires successfully enabled/flushed mouse
capture, enabled clicks, application/composer focus, an active owner and no
modal; it reads clipboard text once and never synthesizes Submit or consumes a
following Enter. Nonempty `SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` disables
local clipboard paths. A shared focus-event latch survives surface handoffs;
it is not an independent operating-system foreground-window identity check.
Modal admission joins an existing busy reader even after its running flag has
cleared, while restart intent still follows the prior running state. Terminal
hosts that turn right-click into key records instead of delivering mouse input
still require their separate native/bracketed-paste handling; legacy ambiguous
records are not made distinguishable by this mouse-provenance path.

**OAuth refresh single-flight.** `auth::refresh_stored_oauth` layers an
in-process refresh mutex keyed by config directory over a cross-process
`oauth.refresh.lock` file beside `oauth.json`. The in-process caller re-reads
`oauth.json` and adopts a winning token instead of posting a second refresh.
The exchange and persist window then takes the file lock (20 s wait, 25 ms
poll); inside it the caller re-reads storage again, performs at most one token
POST, and commits with a compare-before-commit write. If the lock cannot be
opened or locked, the refresh continues unsynchronized because the CAS re-read
and the 401 retry path remain the correctness backstop. `api::ApiClient`
refreshes at most once per request run. `apiKeyHelper` execution has a separate
single-flight (`API_KEY_HELPER_RUN`) so concurrent cold reads run the helper
once.

### Model Catalog and Capability Tiers (`model_catalog.rs`, `model_tiers.rs`)

**Purpose**: Provider-neutral model metadata and the agent/tool capability selector.

**ModelCatalog**:
- A provider-scoped table of `ModelDescriptor` values: capability bits, context window, default/upper output limits, thinking-budget ceiling, optional pricing, and display name.
- `lookup_known` matches a raw ID by prefix plus a recognised version/provider suffix; an unknown ID never inherits a family from a substring. `lookup` falls back to the provider's conservative default descriptor.
- `catalog()` returns the installed override when present, otherwise the built-in table. `install` is the single replacement seam; `main.rs` does not need to call it.
- Consumers: request beta/feature gates call `lookup_known` and keep their legacy branch for unknown IDs; compact/context calculations use `lookup` for context, output, and thinking limits; provider request building reads the same capability bits.

**Capability tiers**:
- `ModelTier::{Fast, Balance, Quality}` with case-insensitive parsing.
- `AgentModelRoutes::select` resolves either an opaque `model` reference or a `modelTier`; supplying both is an error.
- `modelSelection.<tier>` binds a capability to a deployment. An unmapped tier or `inherit` resolves to the parent; a mapping bound to a different or unverified provider is refused.
- `modelAliases` is interpreted only for explicit entries. A string value may name a capability or an exact deployment; the object form `{ "model": ..., "tier": ... }` attaches a capability to an opaque ID.
- The selected model is checked against the session's model policy before it is returned.

### Session Management (`session.rs`, `session_jsonl.rs`)

**Purpose**: Conversation state persistence and retrieval.

**Rust-Native Format**:
- Versioned JSON store (not JSONL)
- Messages with role, content, tool calls, tool results
- Session metadata: ID, title, parent, fork lineage, working directory
- File locking (`fs4`) for concurrent access safety

**Operations**:
- Create new session
- Resume by ID
- Fork with history preservation
- Rewind to message checkpoint
- Export (without credentials)

**Migration**: Legacy JSONL sessions can be imported via `--migrate-session` (one-way, with validation).

**Session index.** `SessionStore` keeps a hidden `.sessions-index.json` sidecar beside the session files. It is a cache, never the source of truth:

- `SessionIndex` carries a whole-file schema version; each `SessionIndexEntry` also carries its own version and a list-relevant projection of one session.
- `refresh_index` scans `*.json` files while skipping the sidecar, validates each entry by version, file size, and mtime, and recomputes an FNV-1a content hash when the stamp moved. A changed body triggers a full read and rebuild; a moved mtime with the same hash updates only the stamp.
- Entries for files no longer present are dropped. The rebuilt index is committed atomically; a failed index write is reported but does not fail the listing.
- `list`, `latest`, and `search` read the index; a warm index can list a thousand sessions without parsing session bodies. `save` updates the entry for the saved session.
- Damaged session files are recorded as read errors and skipped without renaming them.

**Atomic persistence (`fs_atomic.rs`).** One writer backs settings, plugin state, and task-store documents. It creates a temporary file in the destination's own directory, writes and optionally fsyncs the bytes, preserves the existing permissions, optionally applies an ACL callback, and commits with `tempfile::persist`. On Windows, `persist` uses `MOVEFILE_REPLACE_EXISTING`; a failed commit drops the temp file and leaves the previous destination untouched. Callers must create the parent directory; the writer deliberately does not resolve symlinks. `auth.rs`, `model_runtime.rs`, and `doge_config.rs` still carry their own writers and are migration candidates.

### Tool System (`rust/tools/mod.rs`, `rust/tools/*.rs`)

**Purpose**: Extensible tool execution with permission control.

**Built-in Tools**:
- **File Operations**: `Read`, `Write`, `Edit`, `Glob`
- **Search**: `Grep` (content search)
- **Process**: `Bash`, `PowerShell`
- **Agent**: Subagent spawning, `TaskOutput`, `TaskStop`
- **Plan Mode**: `EnterPlanMode`, `ExitPlanMode`
- **Background / Scheduling**: `CronCreate`, `CronDelete`, `CronList`
- **Worktrees**: `EnterWorktree`, `ExitWorktree`
- **Interaction / Web**: `AskUserQuestion`, `WebFetch`, `WebSearch`
- **Workflow / skills**: `TodoWrite`, `TaskCreate`, `TaskGet`, `TaskList`,
  `TaskUpdate`, `Skill`
- **LSP**: `LSP`, advertised only when `ENABLE_LSP_TOOL` is truthy and a server
  is connected
- **MCP**: Dynamic tool discovery from MCP servers

**Permission System** (`rust/permissions.rs`, `rust/permission_prompt.rs`):
- Permission modes: `default`, `acceptEdits`, `bypassPermissions`, `dontAsk`, `plan`
- Path validation: Sandbox enforcement, working directory boundaries
- Security gates: Bash command analysis, destructive operation detection

### Agent Worktrees and Lifecycle Safety

`isolation: "worktree"` is created by `rust/agents.rs` under
`<repo>/.claude/worktrees/<slug>` on branch `worktree-<slug>` (a nested `/` in
the slug flattens to `+` in the branch). Slugs are limited to 64 bytes and
reject empty, `.`, `..`, traversal, and non-portable segments.
The base is an already-present `origin/HEAD` when it resolves, otherwise the
current `HEAD`; this port does not fetch during worktree creation.

Cleanup fails closed. A worktree with a dirty status or commits after its
creation head is kept and its path/branch are reported. A missing creation head
is treated as "cannot prove clean" and is kept. A provably clean tree is removed
with `git worktree remove --force` and its temporary branch is deleted; a
removal failure is surfaced separately rather than reported as an intentional
keep.

Foreground runs hold a `PendingWorktreeCleanup` guard, so every early return or
unwinding panic removes a clean tree and never leaks it. Background runs wrap
the execution phase in `catch_unwind`, settle the task registry even on panic,
release `TaskOutput` before potentially slow Git cleanup, and keep the resume
lease until cleanup and notification finish so a retry cannot overlap them. A
launch that fails before the worker thread starts applies the same keep/remove
rule immediately.

The agent lifecycle state machine is `Created -> Starting -> Running`, with
`Paused`, `WaitingForInput`, `Stopping`, and the terminal states `Stopped`,
`Failed`, and `Cancelled`. Terminal states are irreversible. Cleanup handlers
run once at settlement; one failing handler does not prevent later handlers from
running, and the failure is reported on the lifecycle event. The lifecycle
event log is capped at 10,000 entries.

Resource limits are explicit and validated before a run: the default is 100
turns, 500 tool calls, 400,000 input tokens, 16,000 output tokens, one hour,
2048 MB peak memory, and a five-minute per-tool timeout. Terminal diagnostics
are retained for at most 256 agents.

### MCP Integration (`rust/mcp/mod.rs`, `rust/mcp/legacy.rs`, `rust/child_mcp.rs`)

**Purpose**: Model Context Protocol server lifecycle and tool discovery.

**Supported Transports**:
- **stdio**: Child process communication
- **HTTP / SSE / WebSocket**: Remote MCP servers. The startup registry connects
  the same `McpServerEntry` set through stdio, HTTP, SSE, WebSocket, IDE
  SSE/WS, or claude.ai proxy clients. `mcp add` writes stdio, SSE, or HTTP
  entries; WebSocket entries are accepted from configuration.
- The Rust-only `mcp <config.json> ...` helpers load explicit **stdio** config
  files and are not the general transport registry.

**Operations**:
- Server discovery from `.mcp.json`, plugin manifests, explicit config
- Tool list fetching
- Tool invocation with JSON-RPC 2.0
- Prompt and resource discovery

**Command Interface**:
```bash
codeness mcp add --transport stdio|sse|http NAME ...   # configured scopes
codeness mcp add-json NAME '{"type":"sse","url":"..."}'
codeness mcp list
codeness mcp get NAME
codeness mcp remove NAME

# Rust-only explicit stdio config helpers
codeness mcp list CONFIG.json
codeness mcp prompts CONFIG.json
codeness mcp resource CONFIG.json SERVER URI
```

### Terminal UI (`rust/tty.rs`, `rust/tty/`)

**Purpose**: Interactive REPL with editor integration.

**Features**:
- Multi-line input with external editor support
- History navigation
- Model picker (Alt+P)
- Slash command expansion
- Live busy-turn composer and cancellation
- Progress and transcript rendering
- OSC-52 clipboard integration

`rust/tty.rs` owns shared state and the event loop; focused modules live in
`rust/tty/` (`ui.rs`, `ui/design.rs`, `live_band_layout.rs`, `pending_effort.rs`,
`theme*.rs`, dialogs, keybindings, and input helpers). The inline prompt surface
is a priority stack, not a second transcript:

- **Session rail**: one non-wrapping row with the model first, then project,
  billing, and a short session id as width allows. Compact terminals keep only
  the model.
- **Conversation preview**: newest transcript rows capped at 3 / 6 / 8 for
  Compact / Standard / Wide. It never takes the editor or status row and is
  suppressed while a dialog, search, suggestion list, or multiline editor owns
  the screen.
- **Composer and primary status row**: the composer is mandatory. When rows are
  scarce, preview and welcome chrome are dropped first, then progress and
  panels, then secondary status rows; the editor and one status row survive.

The effort chip is part of the primary status row. It shows the session's
resolved effort report, with a symbol plus text: `● high requested`, compact
`● high`, or the bare `●` before it is dropped. During a busy turn, the status
row can also show a pending `/effort` change as
`next request: ...`; it does not relabel the request already in flight.

### Output System (`output.rs`, `print_io.rs`, `structured_io.rs`)

**Purpose**: Format-agnostic response rendering.

**Formats**:
- **text**: Plain text (default)
- **json**: Structured result envelope
- **stream-json**: NDJSON stream with events

**Destinations**:
- stdout (foreground requests)
- Background logs (`~/.codeness/background/`)
- Remote transport (WebSocket, CCR v2)

**Error log sink (`error_log.rs`)**:
- A process-global `ErrorLogState` holds a 100-entry in-memory ring, a bounded 1024-event pre-sink queue, the attached sink, an eviction counter, and the last API request marker.
- `log_error` appends to the ring and either forwards to the attached sink or queues the event. Sink callbacks run after the state lock is released, so a sink that logs again cannot deadlock.
- `attach_error_log_sink` is idempotent: the first sink wins, and queued events are replayed outside the lock. `attach_default_file_sink` installs the append-only JSONL `FileErrorLogSink` at `<config>/error.log`; the sink has its own write lock so concurrent callbacks cannot interleave lines.
- `ErrorLogWatermark` plus `errors_since` scope `error_during_execution.errors[]`-style reads to the current turn. `main` attaches the default file sink as early as possible and logs the final run error; a missing or unwritable config directory is non-fatal.

### Transport Bounds

Remote and local transports are bounded rather than relying on the OS or peer
to close a bad connection:

- **SSE transport** (`remote_transport.rs`): reconnect backoff is 1 s to 30 s
  with a 10-minute give-up budget; the stream idle timeout is 60 s; the
  undecoded frame-tail cap is 1 MiB on the transport and 8 MiB on the general
  byte decoder; the inbound event queue is 1,024; POST retries are bounded to
  10 attempts, a 60 s retry budget, and a 15 s per-request timeout.
- **Hybrid transport**: WebSocket reads with HTTP POST writes, a 100 ms stream
  event flush window, 500-message batches, a 100,000-message queue cap, a 15 s
  POST timeout, and a 3 s close grace period.
- **WebSocket transport**: 1,024-frame inbound queue, 1 s to 30 s reconnect
  backoff, 10-minute give-up budget, and 1002/4001/4003 as permanent close
  codes.
- **Direct connect** (`direct_connect.rs`): 30 s session-creation HTTP timeout,
  1 MiB bounded JSON response, and a 10-minute WebSocket read timeout by
  default.
- **Upstream proxy** (`upstream_proxy.rs`): 512 KiB tunnel chunks, 8 KiB
  `CONNECT` header budget, 5 s CA fetch, 25 ms duplex poll, and a 30 s
  application keepalive.
- **MCP** (`mcp/legacy.rs`): 8 MiB JSON-RPC frame/SSE body cap; 30 s connect
  deadline; 60 s per-request deadline; tool calls use the legacy
  100,000,000 ms default unless `MCP_TOOL_TIMEOUT` overrides it; remote HTTP and
  WebSocket clients enforce the same frame bound. `headersHelper` has a 10 s
  deadline and the process is killed at the deadline.

These are fail-closed bounds: a silent stream, an unterminated frame, or a peer
that stops reading produces a readable error or a bounded retry, not an
unbounded buffer or parked thread.

### Hooks System (`hooks.rs`)

**Purpose**: User-defined command/HTTP hooks triggered at lifecycle events.

**Hook Types**:
- **Command hooks**: Shell commands with environment variables
- **HTTP hooks**: POST requests with JSON payloads
- **Prompt hooks**: One model call behind `PromptHookModelRunner`
- **Agent hooks**: Multi-turn model/tool run behind `AgentHookModelRunner`;
  `main.rs` installs the production runner

**Events**:
- Tool: `PreToolUse`, `PostToolUse`, `PostToolUseFailure`
- Session/prompt: `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `Stop`,
  `StopFailure`, `SubagentStart`, `SubagentStop`
- Compaction/config/worktree: `PreCompact`, `PostCompact`, `ConfigChange`,
  `WorktreeCreate`, `WorktreeRemove`, plus the remaining names in
  `HookEvent::ALL`

### Background Jobs (`tools/background_tasks.rs`, `tools/cron.rs`)

**Purpose**: Detached request execution with process management.

**Commands**:
```bash
codeness --background -p "prompt"  # Start background job
codeness ps                        # List running jobs
codeness logs ID                   # View job output
codeness attach ID                 # Attach to job (headless)
codeness kill ID                   # Stop job
```

**Limits**:
- `--background` workers use a per-session JSON registry with atomic record
  replacement and a lock whose liveness check uses process creation identity,
  not a reusable PID. `kill` refuses a reused or unprovable PID.
- `logs` reads at most the last 1 MiB, and `attach` replays the log then follows
  until the worker is terminal.
- Tool background shells cap combined output at 5 GiB, stop appending and kill
  the process tree at the cap, and `TaskOutput` reads at most 8 MiB per call.
  Its wait timeout is capped at 600,000 ms.
- `CronCreate` allows at most 50 session and durable jobs combined. Recurring
  jobs auto-expire after seven days; one-shot jobs fire once and delete.
- The shared turn queue admits at most 512 pending user prompts.

### Git Integration (`git_state.rs`, `git_operation.rs`, `git_diff.rs`)

**Purpose**: Repository state inspection and worktree management.

**Operations**:
- Branch/remote/HEAD detection
- Diff generation
- Worktree creation/removal
- Safe Git boundaries (no arbitrary directory deletion)

**Worktree Commands**:
```bash
codeness worktree create NAME [REPOSITORY]
codeness worktree remove PATH
```

### Plugins and Skills (`plugins.rs`, `plugin_grammar.rs`, `skills.rs`)

**Purpose**: Plugin and skill discovery from local/remote sources. Plugins may
contribute commands, prompt skills, command/HTTP hooks, and MCP server
declarations. Native plugin components are not activated.

**Supported Sources**:
- Local directories
- GitHub repositories
- Git repositories
- npm packages
- pip packages

**Bundle Format**: `.mcpb` / `.dxt` (DEFLATE-compressed)

**Discovery**:
- Project `.claude/` directories
- User plugin directory (`~/.codeness/plugins/`)
- Marketplace manifests

**Hardening**:
- Plugin manifests and hook documents are read with 4 MiB limits. Component
  source paths are canonicalized and must stay inside the plugin root.
- `.mcpb` / `.dxt` extraction enforces a 1 GiB total archive cap, 512 MiB
  per-file cap, 100,000-entry cap, and a 50:1 compression-ratio limit before
  extraction; ZIP paths, methods, CRCs and sizes are parsed in-tree.
- Downloads cap redirects at five and reject an oversized `Content-Length`
  before reading the body.
- Skill `SKILL.md` files are size-limited (1 MiB) and parsed as structured
  metadata. Skill-relative file references reject absolute paths, drive paths,
  `..` traversal, colons, and empty segments. Listing descriptions are capped
  at 250 characters, and a skill's `allowed-tools` is validated against the
  available tool pool before activation.

### MCP and Tool Hardening

- Project-scope `.mcp.json` entries remain pending until workspace trust
  approves them; rejected servers stay rejected and `enableAllProjectMcpServers`
  can approve the set. Project/local `headersHelper` commands do not run in an
  interactive untrusted session.
- Enterprise `managed-mcp.json` is exclusive: it replaces user/project/plugin
  sources instead of adding to them. Policy gates can also lock sources or the
  whole MCP surface.
- Server names are validated before write, URLs with embedded credentials are
  rejected, and unsupported transport names fail closed. Missing `${VAR}`
  references are reported by name, not value.
- MCP output defaults to 25,000 tokens (100,000 characters). The general
  tool-result ceiling is 100,000 tokens (400,000 bytes); per-result persistence
  uses the tool's declared threshold, clamped to 50,000 characters, and the
  per-message aggregate cap is 200,000 characters. Oversized results are
  written to a session-private tool-result directory with sanitized path
  components.
- MCP tool names always carry the legacy `mcp__{server}__{tool}` namespace, so
  two servers with distinct names never collide even when their native tool
  names match. When two different server config keys normalize onto the same
  prefix (e.g. `my.srv` and `my_srv` both become `my_srv`) and their tools
  collide, `--mcp-tool-prefix` (default `auto`) decides:
  - `auto` — the first server (install order) keeps the bare `my_srv` name for
    a colliding tool; each later server in the group gets a unique qualifier
    (`my_srv_2`, `my_srv_3`, …), so both stay addressable. Non-colliding tools
    keep their bare name. A single-server session never changes a name.
  - `always` — qualify every tool of a shared-prefix server.
  - `never` — historical first-wins: the loser is dropped (cross-server
    collisions warn at startup).
  The collision set is reported once at registration as a stderr banner naming
  the qualified names. Dispatch keys the registry on the advertised name, so a
  qualified `tool_use` resolves back to the right server and native tool. The
  qualified names would otherwise duplicate the legacy `mcp__` prefix
  (`mcp__my_srv_2__shared`, not `my_srv__shared`). Same-server collisions (one
  server whose two native tool names normalize onto each other) stay first-wins
  outside `always`, matching legacy behavior.

### Credential Storage and Windows ACLs

Environment variables remain the highest-precedence credential source. The CLI
also persists some credentials:

- `auth login` and refresh-token login write `oauth.json`.
- GitHub device-flow login writes `github_token.json`.
- Imported custom-provider API keys write the secure sidecar
  `.credentials.json`, separate from the public provider document.

`oauth.json` and `github_token.json` use `write_private_credential_file`:
the JSON payload is encrypted with current-user Windows DPAPI, wrapped in a
versioned `codenessCredential` envelope, written to an exclusively created
sibling temp file, fsynced, and committed with `tempfile::persist`. A symlink
destination is refused. Legacy plaintext files are still readable and are
replaced with the protected form on the next write. Credential reads are
size-bounded and reject corrupt or unsupported envelopes.

After the atomic commit, the writer drops inherited ACEs and grants full control
only to the current user, `SYSTEM`, and `BUILTIN\Administrators` with `icacls`.
The parent directory keeps its inherited ACL, so each write re-applies the file
ACL. If `icacls` is missing, the username is unavailable, or the command fails,
the operation returns an explicit reduced-ACL warning instead of claiming
protection. Plaintext provider sidecars apply the same DACL step.

The MCP OAuth/IDP store is a separate JSON file and currently uses a direct
plaintext write without the DPAPI envelope or ACL helper. Its file is still
inside the CodeNess config directory; the hardened writer above does not cover
it. Diagnostics report credential source names and presence, never secret
values.

### Remote Connectivity (`direct_connect.rs`, `remote_transport.rs`)

**Purpose**: WebSocket-based remote session execution.

**Modes**:
- **Direct Connect**: Unauthenticated WebSocket (loopback only without `--dangerously-skip-permissions`)
- **Remote Control**: Authenticated WebSocket with bearer token
- **SDK Remote**: Managed Agents backend

**Security**:
- TLS required for non-loopback
- Bearer token validation
- Tool approval flow

## Data Flow

### Single-Request Flow

```
User Input
  ↓
Bootstrap Classification
  ↓
CLI Argument Parsing (clap)
  ↓
Config Resolution
  ↓
Auth Credential Lookup
  ↓
Session Load/Create
  ↓
System Prompt Assembly
  ↓
MCP Server Discovery
  ↓
API Request (with tool definitions)
  ↓
← Streaming Response
  ↓
Tool Execution (with permission checks)
  ↓
Tool Results → API (tool use loop)
  ↓
Session Persist
  ↓
Output Rendering
```

### Model and Effort Resolution Flow

```
Model selection                          Effort selection
  CLI --model / env / settings             CLI --effort / /effort / agent effort
        ↓                                        ↓
  ModelRuntime.selected_model               ModelRuntime.app_effort
        ↓                                        ↓
  AgentModelRoutes.select                   EffortEnv.resolve(env, app)
  (tier or opaque ID, policy check)         (env auto/unset masks app)
        ↓                                        ↓
  Provider deployment                       RichOptions.effort
        ↓                                        ↓
  ApiClient request                         Thinking/effort intent
                                            (off | auto | level | budget)
                                                 |
                                            request_options
                                            (operator off, capability,
                                             zero/conflict errors)
                                                 |
                                            provider adapter
                                            (output_config.effort,
                                             reasoning/effort,
                                             thinking/budget_tokens)
                                                 |
                                            final wire clamp
                                                 |
                                            EffortReport from wire
```

**Precedence.** Environment `CLAUDE_CODE_EFFORT_LEVEL` is highest: a concrete level overrides the in-process choice, while `auto`/`unset` explicitly masks it and leaves the level unset. Otherwise the in-process choice wins, in this order: `/effort` over `--effort`, then the selected agent's `effort`, then `--thinking enabled` implied `high`. If none is present, saved `effortLevel` (or the Rust-only disabled marker) applies; otherwise effort is auto. `none` is a hard off signal. `max` is sent unchanged.

**Thinking budget.** `--max-thinking-tokens`, settings, and `MAX_THINKING_TOKENS` resolve to at most one budget. An explicit request budget outranks the environment fallback, including `MAX_THINKING_TOKENS=0`; a zero budget is rejected at the request boundary rather than silently disabling a positive caller budget. Explicit `adaptive` carries no numeric budget (legacy discards it). `CLAUDE_CODE_DISABLE_THINKING` is a final hard off; when it is set, the level, thinking mode, and budget are removed before the adapter runs.

**Provider mapping.** Anthropic Messages uses `output_config.effort` for a named level and `thinking.budget_tokens` for manual thinking. OpenAI Chat standard uses `max_completion_tokens` plus `reasoning_effort`; Responses uses `max_output_tokens` plus `reasoning.effort`. Gateway Chat uses `enable_thinking` and may carry `thinking_budget`. Numeric effort retains legacy compatibility: Responses maps it to `high`, Gemini maps it to 8192, and Anthropic rejects it with an actionable budget hint. A budget is clamped below the actual output cap; the Anthropic 1024 floor is applied only when the cap can carry it. When the cap cannot hold a valid budget, the wire degrades to adaptive/off and the report follows that wire result.

**Provider selection.** `ProviderKind` distinguishes Anthropic Messages,
OpenAI Chat, OpenAI Responses, Gemini-compatible requests, and the cloud
Anthropic variants. `ModelCatalog` is provider-scoped: exact known IDs get
capabilities, context/output/thinking limits and pricing; unknown IDs get the
provider's conservative descriptor or that adapter's legacy fallback. An
unknown spelling never inherits a family from a substring.

`Chat` has a separate gateway negotiation mode. `CODENESS_CHAT_EFFORT_MODE=auto`
uses standard `reasoning_effort` only at `api.openai.com`; other hosts use
`enable_thinking` and include a level when selected. `standard` forces the
standard fields, and `toggle-only` omits the gateway level. A one-time field
rejection retry is remembered per `(gateway origin, model)` and cleared by an
explicit effort change, model swap, or provider rebuild. A request already in
flight is never restarted by `/effort` or `/model`.

`--fallback-model` is an overload-only switch on the same provider. It is not a
family alias and does not change the selected model for normal requests.

**Retry behavior.** A `max_tokens` context-overflow retry lowers the output ceiling. The next attempt rebuilds the provider body, so a budget generated or clamped from the old ceiling is recomputed against the new one. A cached Chat effort rejection is scoped to the gateway origin and model; `/effort`, a model swap, or a provider rebuild clears it before the next request. An in-flight request is never restarted by `/effort` or `/model`.

Known model IDs consult `ModelCatalog` for capabilities and limits; unknown IDs use the conservative descriptor or the owning module's legacy fallback. Effort availability is checked with the same provider/model tuple used by the adapter. If a model does not support effort, the request omits the field and the report says unavailable instead of claiming agreement; no silently cached downgrade is kept.

### Session Listing Flow (Index)

```
list / latest / search
        ↓
  refresh_index
        ├─ load .sessions-index.json (version check)
        ├─ scan *.json except the sidecar
        ├─ validate entry: version, size, mtime
        ├─ if stamp moved: FNV-1a content hash
        │     ├─ same hash → update stamp only
        │     └─ changed   → full read, rebuild entry
        ├─ drop entries for missing files
        └─ write index atomically on change
        ↓
  SessionSummary rows / latest session
        ↓
  full Session read only when the caller asks for content
```

### OAuth Refresh Flow (Single-Flight and Cross-Process Lock)

```
provider returns 401
        ↓
  ApiClient refresh (at most once per request run)
        ↓
  refresh_stored_oauth(config_dir, failed_token)
        ↓
  acquire per-config-dir in-process flight mutex
        ↓
  re-read oauth.json
        ├─ another caller stored a different token → adopt it
        ├─ locally fresh / no refresh token / wrong scopes → stop
        └─ otherwise → acquire oauth.refresh.lock (20 s wait)
                          ↓
                    re-read oauth.json inside the file lock
                          ├─ another process stored a different token → adopt it
                          └─ otherwise → one token POST
                                            ↓
                                      compare-before-commit write
                                            ↓
                    release file lock and mutex; queued callers re-read/adopt
```

### Error Logging Flow

```
log_error / log_mcp_error / log_mcp_debug
        ↓
  process-global state lock
        ├─ append to 100-entry ring
        └─ sink attached?
             ├─ yes → clone sink, unlock, forward
             └─ no  → bounded 1024-event queue (count evictions)
        ↓
  FileErrorLogSink: append one JSONL line to <config>/error.log
        ↑
  main attaches the file sink at startup and replays queued events
```

### Interactive REPL Flow

```
TUI Initialize
  ↓
┌─────────────────────┐
│  User Input         │
│  (editor/inline)    │
└──────┬──────────────┘
       ↓
  Parse Slash Command?
    ├─ Yes → Command Expansion
    └─ No → User Message
       ↓
  Append to Session
       ↓
  → Single-Request Flow
       ↓
  Display Response
       ↓
  Wait for Next Input ──┘
```

### MCP Tool Discovery

```
Session Start
  ↓
Discover MCP Configs
  ├─ Project .mcp.json
  ├─ Plugin manifests
  └─ Explicit config file
  ↓
For Each Server:
  ├─ Apply policy, scope, approval and transport gates
  ├─ Connect stdio child, HTTP/SSE/WS endpoint, IDE transport or proxy
  ├─ Initialize Handshake
  ├─ List Tools
  └─ Build Tool Definitions
  ↓
Merge with Built-in Tools
  ↓
Include in API Request
```

## Module Dependencies

### Core Dependencies

```
main
 ├─ bootstrap
 ├─ cli_args
 ├─ config
 │   ├─ fs_atomic (atomic document commits)
 │   └─ doge_config (legacy compatibility)
 ├─ auth (OAuth single-flight, API-key helper cache)
 ├─ model_catalog
 ├─ model_tiers
 │   └─ routes (agent model/tier resolution)
 ├─ session
 │   ├─ index (.sessions-index.json)
 │   ├─ session_jsonl
 │   └─ messages
 ├─ api
 │   └─ providers
 ├─ tools
 │   ├─ file_tools
 │   ├─ bash_security
 │   └─ permissions
 ├─ mcp
 │   └─ child_mcp
 ├─ output
 │   ├─ tty
 │   ├─ print_io
 │   └─ error_log (ring, queue, JSONL sink)
 └─ hooks
```

### Circular Dependency Avoidance

- **Context Objects**: Shared state passed down rather than global
- **Trait Abstractions**: `ToolExecutor`, `OutputWriter`, `PermissionGate`
- **Message Passing**: Async channels for tool → main communication

## Migration Strategy

### TypeScript → Rust Boundaries

**Fully Ported** (Rust-native):
- Core request loop
- API communication
- Session persistence (Rust format)
- Local tool execution
- MCP discovery/execution (stdio, HTTP, SSE, WebSocket, IDE and claude.ai proxy)
- Background jobs
- Git worktrees
- OAuth login/refresh and credential storage

**Partially Ported**:
- TUI (Windows terminal surfaces are implemented; account catalogs and some
  remaining interactive pickers are still migration work)
- Plugins (commands, skills, hooks and MCP declarations; native components not
  activated)
- Hooks (all `HookEvent` variants load; command, HTTP, prompt, agent, and
  worktree executors are wired)

**Not Yet Ported or Explicitly Unavailable**:
- Interactive Chrome/computer-use CLI integration
- Update/install/rollback service parity
- Full bidirectional remote-control transport
- Console API-key creation from OAuth profile management
- Native plugin components
- Automatic legacy JSONL fallback (one-way import is available)

### Coexistence Model

- **Rust Binary**: `codeness.exe` under Cargo's configured `target_directory`
  (`release\` for a native build; Windows-only)
- **No Second Runtime**: `src/` is reference material; the npm legacy entry
  point is historical and `src/bootstrap-entry.ts` is absent
- **Separate Data Directories**: `~/.codeness/` (Rust), `~/.doge/` (legacy
  compatibility read-through)
- **Read-Through**: Rust can read selected legacy Doge provider configuration
  without writing it
- **Migration Path**: `--migrate-session` for one-way JSONL import

## Testing Strategy

### Unit Tests

- Module-level `#[cfg(test)]` blocks
- Property-based testing for parsers (Bash security, PowerShell AST)
- Fixture-driven tests for complex logic

### Integration Tests

- `tests/` directory (top-level)
- Full CLI invocations
- Session lifecycle verification
- MCP server mocking

### Verification

```bash
cargo test --locked                          # All tests
cargo test --locked --test <target>          # One integration target
cargo fmt -- --check                         # Code formatting
cargo clippy --locked --all-features --all-targets -- -D warnings
```

The Windows PTY/MCP fixtures spawn `python` by name, and the launcher tests
require Node 24+ on `PATH`; neither dependency is a Rust crate.

### Clean and serial test runs

Tests that resolve model names, effort, fast mode, or credentials read the process environment. Remove host-injected `CLAUDE_*`, `ANTHROPIC_*`, `CODENESS_*`, `OPENAI_*`, and `DOGE_*` variables before a representative run. On Windows PowerShell, use `Remove-Item Env:NAME -ErrorAction SilentlyContinue`; do not print variable values.

Process-global state (current directory, environment, background registry, hook stores, error ring) and loopback sockets need one test thread. Run the groups through `scripts\test.bat serial [filter]`, which is `cargo test --bin codeness -- --test-threads=1` with an optional filter. The timing-sensitive trio called out in the changelog is the session-index warm-list check, the MCP `headersHelper` deadline check, and the MCP loopback OAuth flow/reconnect check; they pass in the serial lane.

## Performance Considerations

### Request Latency

- **Connection Pooling**: `reqwest` maintains HTTP/2 connection pool
- **TLS**: Rustls (pure Rust, no OpenSSL dependency)
- **Streaming**: Incremental SSE parsing with `eventsource-stream`

### Session Storage

- **File Locking**: `fs4` for concurrent safety
- **Atomic Writes**: Write to temp file → rename (via `tempfile` crate)
- **Lazy Loading**: Messages loaded on-demand for large sessions

### Memory Usage

- **Streaming Responses**: Avoid buffering full response in memory
- **Tool Output**: Bounded buffers with backpressure
- **Image Resizing**: `image` crate with limited format support (png, jpeg, gif, webp)

## Security Model

### Sandboxing

- **Path Validation**: All file operations validated against working directory roots
- **Bash Security**: Command parsing with destructive operation detection
- **MCP Isolation**: stdio servers run as child processes (no shared memory)

### Credential Handling

- **Environment First**: Environment variables outrank stored CLI credentials
- **Protected OAuth Files**: `oauth.json` and `github_token.json` use a
  current-user DPAPI envelope plus a hardened Windows DACL
- **Separate Provider Sidecar**: Custom-provider API keys live in
  `.credentials.json`, never in the public config or provider document
- **MCP OAuth Store**: A separate plaintext JSON file; it is not covered by the
  DPAPI/ACL credential writer
- **TLS Enforcement**: HTTP rejected for non-loopback endpoints

### Permission System

- **Explicit Approval**: User confirms destructive operations
- **Mode-Based Control**: `default`, `acceptEdits`, `bypassPermissions`, `plan`
- **Tool Categorization**: Read-only vs. mutating operations

## Extension Points

### Adding a New Tool

1. Define tool schema in `rust/tools/mod.rs`
2. Implement execution logic in dedicated module
3. Add permission classification
4. Register in tool list builder
5. Add tests

### Adding a New Provider

1. Implement request format in `rust/providers.rs`
2. Add authentication method in `auth.rs`
3. Update `ProviderKind` enum
4. Add CLI arguments in `cli_args.rs`
5. Document in README

### Adding a New Slash Command

1. Add command definition in `slash.rs`
2. Implement expansion logic
3. Add to command registry
4. Document in `--help` output

## Future Architecture Directions

### Planned Improvements

- **Async Tool Execution**: Parallel tool calls with `tokio`
- **Native Plugins**: Wasm or native .so/.dll components
- **Cross-Platform**: Remove Windows-only restriction

### Open Questions

- **Session Format Evolution**: Versioning strategy for schema changes
- ~~**MCP Tool Conflicts**~~: resolved — `--mcp-tool-prefix auto|always|never` qualifies colliding tools (`auto` default) so neither is inaccessible; same-server normalization collisions remain first-wins outside `always`.
- **Large Context Handling**: Incremental context windows, smart truncation
- **Multi-Agent Coordination**: Session-to-session communication protocol

---

**Last Updated**: 2026-12-03
**Version**: 0.2.0 (Unreleased changes)
