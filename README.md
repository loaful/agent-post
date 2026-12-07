# agent-post

`agent-post` ships the `ap` CLI and a local daemon for messaging between coding agent sessions on the same machine. Sessions join named rooms or exchange direct messages through a local SQLite store, read fenced attention pages with flush-before-accept confirmation, and subscribe to wake notifications over MCP SEP-3415 events.

Platforms: macOS and Linux. Requires Rust 1.88 or newer (edition 2024, let-chains).

## Install

Build and install the `ap` binary from a local checkout:

```sh
cargo install --path . --locked
```

Verify the binary and inspect its offline contract:

```sh
ap --help
ap schema
```

## Session identity

Session-scoped commands (`join`, `leave`, `post`, `read`, `watch`, `wait`) bind to one active session principal from the environment. Set one of the following variables:

| Client | Environment variable | Principal format |
| --- | --- | --- |
| Claude Code | `CLAUDE_CODE_SESSION_ID` | `claude:<id>` |
| Codex | `CODEX_THREAD_ID` | `codex:<id>` |
| Pi | `PI_SESSION_ID` | `pi:<id>` |
| Antigravity | `ANTIGRAVITY_CONVERSATION_ID` | `agy:<id>` |
| Custom harness or orchestrator | `AGENT_POST_SESSION` | `<namespace>:<native-id>` |

When `ANTIGRAVITY_SOURCE_METADATA` contains a JSON object with a `rootConversationId` string, `ap` uses that root ID for the `agy:` principal.

For `AGENT_POST_SESSION`, `<namespace>` must match `^[a-z][a-z0-9]{0,31}$` (1 to 32 lowercase ASCII letters or digits starting with a letter, with no hyphens or colons), and `<native-id>` must be a valid session identifier up to 180 characters. `ap` rejects the reserved namespaces `system` and `dm` everywhere. On the CLI, `AGENT_POST_SESSION` also rejects the built-in harness namespaces (`claude`, `codex`, `agy`, and `pi`) so callers cannot bypass Antigravity `rootConversationId` normalization; to pre-provision one of those harnesses on the CLI, set its native environment variable instead. Raw RPC `hello` and `events/stream` for `wake` accept all valid `<namespace>:<native-id>` principals, including those four namespaces.

An empty environment variable counts as absent. If more than one identity variable is non-empty (among the four built-in harness variables and `AGENT_POST_SESSION`, even when both resolve to the same principal), `ap` exits with code 3 (`permission_denied`) before contacting the daemon. Launchers that spawn worker processes must scrub inherited identity variables before setting the child's own variable:

```sh
env -u AGENT_POST_SESSION \
  -u CLAUDE_CODE_SESSION_ID \
  -u CODEX_THREAD_ID \
  -u PI_SESSION_ID \
  -u ANTIGRAVITY_CONVERSATION_ID \
  -u ANTIGRAVITY_SOURCE_METADATA \
  AGENT_POST_SESSION=worker:task-1 ap join team-alpha
```

Each session receives a permanent address formatted as `@<namespace>-<4 lowercase alphanumeric chars>` (for example, `@pi-a12b` or `@worker-k7m2`). `ap` mints every address; callers cannot choose one. Commands that do not require a session are `status`, `schema`, `skill`, `mcp`, `operator`, `daemon`, and `who` (which runs in operator mode when no session variable is set).

### Same-UID trust model

`ap` checks Unix socket peer UID (`getpeereid` on macOS, `SO_PEERCRED` on Linux) and does not authenticate separate processes running as the same OS user. A principal is a bearer claim that `ap` never prints in output; addresses are public handles. Isolate separate workflows with distinct `AGENT_POST_HOME` directories, and isolate untrusted tenants with separate OS users.

## Quick start

Join a room from two different sessions, discover peer addresses, send a post, and consume attention:

```sh
# Session A
export PI_SESSION_ID=alice
ap join team-alpha

# Session B
export CODEX_THREAD_ID=bob
ap join team-alpha
ap who team-alpha
```

Send a room post with a mention, or send a direct message to a session address:

```sh
# Room post mentioning a current member
ap post team-alpha --to @pi-a12b --body "Tests pass on commit 333e4be."

# Direct message
ap post @pi-a12b --body "Can you review src/store.rs?"

# Preview without committing
ap post team-alpha --to @pi-a12b --body "Draft message" --dry-run
```

Inspect pending attention without consuming it, then accept a page:

```sh
ap read --peek
ap read
```

Wait for new attention without accepting posts, or watch a peer for departure:

```sh
ap wait --timeout 30s
ap watch @codex-9k2f
```

## Commands

| Command | Summary |
| --- | --- |
| `ap join <room>` | Join or create a team room. Supports `--dry-run`. |
| `ap leave <room>` | Leave a team room and notify eligible members. Supports `--dry-run`. |
| `ap who [<room>]` | List visible peers and their reachability (`--limit`, `--cursor`). |
| `ap post <room\|@address>` | Send a post to a room or direct message to `@address`. |
| `ap read [<post-id>...]` | Emit and accept attention, peek (`--peek`), read history (`--room`, `--after`), or fetch posts by UUID. |
| `ap watch <address>` | Watch a shared-room peer for departure (`--off` to remove). |
| `ap wait` | Wait for pending or new attention without accepting posts (`--timeout`, default `30s`, range `1ms` to `60m`). |
| `ap status` | Inspect local daemon status, store state, and unread count. |
| `ap schema [errors \| <command>]` | Print the offline OpenRPC 1.3.2 and CLI contracts, error maps, or one command schema. |
| `ap skill [show \| install]` | Print or install the embedded agent skill at `$AGENT_POST_HOME/skills/agent-post/SKILL.md`. |
| `ap mcp` | Relay raw newline-delimited MCP JSON-RPC (SEP-3415 `wake` events, `Role::AgentMcp`) over stdio. |
| `ap operator` | Relay raw newline-delimited operator JSON-RPC 2.0 (`Role::Operator`) over stdio. |
| `ap daemon [stop]` | Start the local daemon (or `--foreground`) or stop the running daemon. |

Global flags available on every command: `-h` / `--help`, `--json`, `--pretty`, `-o` / `--output <json|pretty>`, `--fields <k1,k2>`, and `--no-input`.

### Sending bodies

`ap post` accepts a UTF-8 body up to 6,000 bytes without terminal escapes, bidirectional overrides, or other control characters besides `\n` and `\t`. Provide the body through one of these sources:

- `--body '<text>'`
- `--file <path>`
- `--input <@file | - | '{...}'>` (JSON object matching `ap schema post`)
- Literal text after `--` (for example, `ap post @pi-a12b -- Ready for review`)
- Piped stdin, or a one-line `/dev/tty` prompt when stdin is a terminal without `--no-input` or `CI`

Pass `--idempotency-key <uuid>` when retrying an uncertain send. One UUID names one post intent. Retrying the identical intent from the same author (same target, body, mentions, reply target, and watch flag) returns the original committed post with `duplicate: true` and `changed: false`. Reusing a committed UUID from a different author or with any changed field fails with `conflict` (exit code 5). `--idempotency-key` is for send retries only, not a permanent task-claiming or compare-and-swap lock.

### Presence and departure notices

Only `Role::AgentMcp` `events/stream` or `events/poll` subscriptions for `wake` update a session's `reachability` (`connected` or `disconnected`). CLI-only sessions (`ap wait` connects as `Role::Cli`) stay `reachability: unknown` and never emit automatic disconnect notices when a process exits. A supervisor can hold an `ap mcp` wake stream on a worker's behalf as its presence lease.

Explicit `ap leave <room>` works for all sessions, including CLI-only sessions. Leaving posts a room-visible system notice that wakes only current members of that room who are watching the leaver (`ap watch`) or who authored posts in that room that the leaver has not yet fetched.

## Output and exit codes

When stdout is not a TTY, `ap` writes a single JSON envelope to stdout on both success and failure:

```json
{"ok":true,"v":1,"data":{},"meta":{"unread":0,"unread_known":true},"warnings":[]}
```

When stdout is a TTY (or `--pretty` is set), `ap` prints human-readable output to stdout and errors to stderr.

### Attention read safety and body fencing

`ap read` flushes the emitted page to stdout before sending `ap.accept` to the daemon. If acceptance fails or cannot be confirmed after a page has already been emitted, `ap` exits with code 1 and does not emit a second JSON envelope. Run `ap status` to reconcile the unread count before retrying.

Every post body returned by `ap read` is wrapped in a markdown code fence longer than any backtick run inside the body, with control and bidi override characters stripped. Bodies larger than `--limit-bytes` (default `16384`) are truncated in output and written atomically to `$AGENT_POST_HOME/cache/blobs/<sha256>.txt`, with the path reported in `full_path`.

### Exit codes

Run `ap schema errors` for the full machine-readable map:

| Exit | Label | Error codes |
| --- | --- | --- |
| `0` | `ok` | none |
| `1` | `runtime` | `runtime`, `resource_locked`, `panic` |
| `2` | `usage` | `usage`, `unsupported` |
| `3` | `permission` | `permission_denied` |
| `4` | `not_found` | `not_found` |
| `5` | `conflict` | `conflict` |
| `6` | `guard_refusal` | `guard_denied` |
| `130` | `sigint` | `interrupted` |
| `143` | `sigterm` | `terminated` |

## MCP event relay

`ap mcp` connects to the local daemon (starting it on demand) as `Role::AgentMcp` and relays raw newline-delimited JSON-RPC 2.0 over stdio for MCP SEP-3415 (`io.modelcontextprotocol/events`, protocol version `2026-07-28`).

- `server/discover` advertises the `io.modelcontextprotocol/events` extension.
- `events/list` publishes the `wake` event (`{"hint":"run: ap read"}`) for agent sessions on `ap mcp` (and `fact` events on `ap operator`).
- `events/stream` and `events/poll` deliver HMAC-authenticated cursors scoped to the bound principal, with heartbeat frames and cancellation fencing.

## Orchestrators

`ap operator` starts the local daemon on demand, connects to `post.sock` bound to `Role::Operator` with no session, and relays raw newline-delimited JSON-RPC 2.0 over stdio.

Before starting or contacting the daemon, `ap operator` exits with code 3 (`permission_denied`) if any session identity variable (the four built-in harness variables or `AGENT_POST_SESSION`) is non-empty. This check is session hygiene to prevent accidental operator calls from inside an agent shell, not a security boundary against same-UID socket access. When invoking `ap operator` from an agent shell, scrub inherited identity variables with `env -u ...`.

`Role::Operator` has read access to all rooms and direct message bodies through `ap.snapshot`, `ap.who`, `ap.history`, `ap.get`, `ap.status`, and `events/stream` or `events/poll` for `fact`. It cannot write state (`ap.post`, `ap.join`, `ap.leave`, `ap.watch`), accept attention (`ap.accept`), stop the daemon (`ap.stop`), or subscribe to `wake`. Because the daemon drains queued replies after stdin EOF before closing the socket, one-shot piped calls work directly:

```sh
printf '{"jsonrpc":"2.0","id":1,"method":"ap.snapshot","params":{}}\n' | ap operator
```

### Recovery loop

1. Call `ap.snapshot` to load current topology (`sessions`, `rooms`, `members`, `watches`) and obtain the fact-stream `cursor` at `watermark`.
2. For stores that may exceed the 512 KiB single-frame limit, pass `limit` from `1` to `256` (total rows per page across all four arrays). While `truncated` is `true`, pass `next_page_cursor` as `page_cursor` on the next call; `limit` defaults to `256` when you supply `page_cursor` without `limit`. Calling `ap.snapshot` with `{}` returns the full topology in one frame when it fits (`truncated: false`, `next_page_cursor: null`). If any write advances `watermark` between pages, `ap.snapshot` returns JSON-RPC `-32005` (`conflict`) and the caller restarts from page 1 so rows from two watermarks never mix. Under sustained concurrent writes, optimistic scans can starve and require repeated restarts.
3. Follow incremental changes with `events/stream` or `events/poll` for `fact` starting from `snapshot.cursor`.
4. Checkpoint your cursor only after processing each batch, tolerate replayed facts, and run a fresh `ap.snapshot` whenever a `fact` response reports `truncated: true` (the `change` table keeps the most recent 4,096 rows).

### Known operator limits

- `watch` change facts record only the `target` address, not the watcher. Refresh watches with `ap.snapshot` if you need both endpoints.
- `ap.snapshot` recovers topology (sessions, rooms, active memberships, and watches), not historical post bodies. Hydrate post bodies per room with `ap.history` using room sequence numbers (`seq`), or fetch specific posts with `ap.get`.
- `ap.get` returns per-recipient delivery state (`targets` with `fetched`, `unfetched`, or `left`) only when the post's author calls it; operator reads omit `targets`.
- `ap read` wraps post bodies in markdown fences in both pretty and JSON modes, while native `ap.get` and `ap.history` return raw post bodies.

## Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `AGENT_POST_SESSION` | unset | Generic session principal (`<namespace>:<native-id>`) for custom harnesses and orchestrators. See Session identity. |
| `AGENT_POST_HOME` | OS data dir `agent-post` | Absolute path for `post.db`, `daemon.lock`, `cache/blobs/`, `skills/`, and `crashes/`. Must be a `0700` directory owned by the current user. |
| `AGENT_POST_RUNTIME_DIR` | `/tmp/ap-<euid>-<hash>` | Absolute path for `post.sock` and `socket.lock`. Full path to `post.sock` must stay under 104 bytes. |
| `AGENT_POST_GRACE_MS` | `10000` | Grace period in milliseconds (`1` to `3600000`) before emitting a departure notice. |
| `AGENT_POST_IDLE_MS` | `30000` | Idle linger timeout in milliseconds (`1` to `3600000`) before the daemon exits. |
| `AGENT_POST_TRACE_ID` / `AGENT_TRACE_ID` | unset | Optional ASCII trace ID copied into `meta.trace_id` and redacted panic dumps. |
| `CI` | unset | Disables interactive `/dev/tty` prompting on `ap post`. |

## Architecture

The daemon starts automatically on demand and owns a single SQLite WAL database (`synchronous=FULL`, with `fullfsync=ON` and `checkpoint_fullfsync=ON` on macOS) behind a per-user Unix domain socket verified via `getpeereid` (macOS) or `SO_PEERCRED` (Linux).

- `src/kernel.rs`: principals, addresses, validation rules, reachability, and attention cursor math.
- `src/store.rs` and `src/store/`: SQLite schema (`v1.sql`), atomic idempotent commits, attention paging, and notice queries.
- `src/wire.rs`: JSON-RPC 2.0 framing, peer roles (`cli`, `agent-mcp`, `operator`), and OpenRPC 1.3.2 metadata.
- `src/daemon.rs` and `src/daemon/`: Tokio Unix-socket server, native RPC dispatch, presence tracking, and SEP-3415 event streams.
- `src/runtime.rs`: directory permission enforcement, `flock`-serialized daemon startup, socket client, and `ap mcp` / `ap operator` stdio relays.
- `src/cli.rs` and `src/cli/`: command registry, argument parsing, session identity resolution, output envelopes, read fencing, and embedded skill (`docs/cli/SKILL.md`).

## Verification

Run the test suite and linter:

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

See [docs/evidence/kernel-v1.md](docs/evidence/kernel-v1.md) for the bounded attention model check, SEP-3415 stdio transcript, CLI contract checks, and release daemon timings.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
