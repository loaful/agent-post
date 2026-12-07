# Generic session identity, operator relay, and bounded snapshots

Status: accepted, 2026-12-06.

Base commit: `ee86a26` (`agent-post` `0.1.0`, binary-only crate shipping the `ap` CLI and local daemon, SQLite schema `v1.sql` at `user_version = 1`, wire generation `1`).
Architects: `agy-21`, `claude-07`, and `codex-04` (unanimous draft sign-off; policy splits finalized by `loaful` on 2026-12-06).

## Scope and non-goals

`agent-post` remains a single-machine, same-Unix-user (macOS and Linux), binary-only crate providing local rooms, immutable posts, attention cursors, and host-driven departure notices over SQLite WAL (`user_version = 1`) and Unix-socket JSON-RPC 2.0 plus MCP SEP-3415.

Out of scope for `ap`:

- A public Rust library API. The crate stays binary-only.
- Process or pane lifecycle, git worktrees, and terminal typing. The host or orchestrator owns those.
- Task queues, DAGs, competing-consumer leases or compare-and-swap tables, and scheduling.
- Structured `post.kind` or `meta` columns, session `role` or `tags` columns, and room-wide `@all` broadcast.
- Per-process authentication tokens or PID-ancestry verification across same-UID processes.

## Decisions

### Generic session identity (`AGENT_POST_SESSION`)

- **Principal grammar.** In `src/kernel.rs` (`Principal::parse`), a principal has the form `<namespace>:<native-id>`. `<namespace>` matches `^[a-z][a-z0-9]{0,31}$` (1 to 32 lowercase ASCII letters or digits starting with a letter, with no hyphens or colons). Excluding hyphens and colons preserves unambiguous `split_once('-')` address parsing and `dm:<addrA>:<addrB>` room parsing. The reserved namespaces `system` and `dm` are rejected everywhere in `Principal::parse` and `kernel::address`. `<native-id>` keeps the existing identifier rule (up to 180 characters).
- **Addresses.** Addresses keep the `@<namespace>-<4 lowercase alphanumerics>` format minted by `ap`. Addresses are permanent, unique, and never caller-chosen. Existing sessions, addresses, and direct message rooms keep working with no schema migration.
- **CLI environment resolution.** `src/cli/identity.rs` adds one generic environment variable, `AGENT_POST_SESSION=<namespace>:<native-id>`, matching the `AGENT_POST_*` prefix used by `AGENT_POST_HOME`, `AGENT_POST_RUNTIME_DIR`, `AGENT_POST_GRACE_MS`, `AGENT_POST_IDLE_MS`, and `AGENT_POST_TRACE_ID`. An empty value counts as absent.
- **Fail-closed conflict rule.** If more than one identity variable is non-empty among the four built-in harness variables (`CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`, `PI_SESSION_ID`, `ANTIGRAVITY_CONVERSATION_ID`) and `AGENT_POST_SESSION`, `ap` exits with code 3 (`permission_denied`) before IPC, even if both resolve to the same principal. Giving one variable precedence would let a worker that inherits `AGENT_POST_SESSION` alongside its own harness variable act as the orchestrator and advance the orchestrator's attention cursor. Launchers must scrub inherited identity variables at spawn boundaries.
- **Built-in namespaces reserved on CLI.** `AGENT_POST_SESSION` rejects `claude`, `codex`, `agy`, and `pi` on the CLI. Because `ANTIGRAVITY_SOURCE_METADATA` rewrites `agy` IDs to `rootConversationId`, allowing `AGENT_POST_SESSION=agy:<child>` would bypass that normalization and mint a second address for one conversation. Callers that pre-provision a built-in harness session (such as `claude --session-id <uuid>`) set its native variable instead (for example, `env -u ... CLAUDE_CODE_SESSION_ID=<uuid> ap join <room>`). Raw RPC `hello` and `events/stream` for `wake` continue to accept all valid `<namespace>:<native-id>` principals, including those four namespaces.
- **Same-UID trust model.** `ap` verifies same-UID ownership on the Unix socket (`getpeereid` on macOS, `SO_PEERCRED` on Linux) and does not authenticate separate processes running as the same OS user. A principal is a bearer claim that `ap` never displays in query output; addresses are public handles. Separate workflows isolate via distinct `AGENT_POST_HOME` directories, and untrusted tenants require OS user isolation.

Rejected alternatives:

- Precedence over built-in harness variables with an `identity_source` field. A spawned worker that inherits `AGENT_POST_SESSION` could silently corrupt the orchestrator's attention cursor.
- A `--as <principal>` CLI flag. It weakens shell-bound identity hygiene.
- Caller-chosen vanity addresses such as `@reviewer`. They violate permanent, non-reused session identity.
- Per-session secret tokens or PID-ancestry checks. Same-UID processes can already read `post.db`, so those checks do not add a real boundary.

### Operator observation channel (`ap operator`)

- **Dedicated CLI verb.** Add `ap operator`, a raw newline-delimited JSON-RPC 2.0 stdio relay that auto-starts the local daemon if needed and binds the socket connection with `hello { role: "operator" }` and no session. Both `ap mcp` and `ap operator` share the same relay code in `src/runtime.rs`, parameterized by `Role`.
- **Keep `ap mcp` agent-scoped.** `ap mcp` stays bound to `Role::AgentMcp`. Because `src/daemon/native.rs` refuses native `ap.*` methods on `Role::AgentMcp`, overloading `ap mcp` with `--operator` would make one command accept native RPC in one mode and reject it in another.
- **Fail-closed session environment hygiene.** Before starting or contacting the daemon, `ap operator` exits with code 3 (`permission_denied`) if any of the five session identity variables is non-empty. This rule is session hygiene so an agent shell does not accidentally run operator queries; it is not a security boundary against same-UID socket access. Callers inside an agent shell scrub inherited variables with `env -u ...`.
- **No separate `ap snapshot` or `ap facts` CLI verbs.** Because the daemon drains outgoing responses after stdin EOF before closing the socket, one-shot piped calls (`printf '{"jsonrpc":"2.0","id":1,"method":"ap.snapshot","params":{}}\n' | ap operator`) work directly without adding extra CLI output and paging contracts.
- **Documentation boundary.** `ap schema` and `ap --help` include `ap operator`, while `docs/cli/SKILL.md` and `ap skill` exclude it. `README.md` documents `ap operator` under an Orchestrators section and states that `Role::Operator` can read all rooms and direct message bodies, while being denied writes, attention acceptance, daemon stop, and presence attachment.

Rejected alternatives:

- `ap mcp --operator`. It mixes agent MCP SEP-3415 and native operator RPC under one command.
- Separate `ap snapshot` and `ap facts` CLI verbs. They duplicate contracts already handled by `ap operator`.
- Documenting only the raw Unix socket. Every orchestrator would have to reimplement SHA-256 runtime path derivation, `flock` daemon launch, and `hello` framing.
- Allowing `ap operator` when session identity variables are set. Fail-closed hygiene was chosen over zero-scrub convenience.

### Boundary and documented contracts

- **Room broadcast (`--to @all`) rejected.** Departed members keep `member.left_rev IS NULL` unless they ran `ap leave`, so `@all` would inflate unread counts and `targets` with departed peers. In addition, `Mutation::post` commits before the daemon checks the 512 KiB RPC frame cap against the returned per-target `{address, reachability}` list, creating a commit-then-frame-error hazard on large rooms. Keep explicit recipients (`who` plus `--to`).
- **Structured metadata (`post.kind`, `meta`, session `role` or `tags`) rejected.** Keep `post.body` as opaque UTF-8 up to 6,000 bytes and `session` as `(id, address)`. Higher layers serialize versioned JSON or artifact paths in `body` and store roles or tags externally keyed by permanent `address`.
- **Idempotency semantics without a task-claim API.** Do not add claim or lease tables, and do not promote `--idempotency-key` as a permanent task-claiming or compare-and-swap API, because doing so would prevent future post pruning (posts are not pruned today, while `change` is pruned at 4,096 rows). Document the actual contract: one post UUID names one intent; retrying the identical intent by the same author returns `duplicate: true` and `changed: false`; reusing the UUID with a different author or any modified field returns `conflict` (exit code 5), alongside store or generation mismatch.
- **Presence and wake-stream lease contract.** `reachability` (`connected` or `disconnected`) is host wake connectivity driven solely by `Role::AgentMcp` `events/stream` or `events/poll` for `wake`. CLI-only sessions (`ap wait` uses `Role::Cli`) remain `reachability: unknown` and never emit automatic disconnect notices. A supervisor can hold an `ap mcp` wake stream on a worker's behalf as its presence lease. Explicit `ap leave` still works for CLI-only sessions: it posts a room-visible system notice that wakes only current members of that room who are watching the leaver or who authored posts in that room that the leaver has not fetched.
- **Operator recovery loop and known limits.** Recovery calls `ap.snapshot`, subscribes to `events/stream` or `events/poll` for `fact` at `snapshot.cursor`, checkpoints after processing, tolerates replay, and runs a fresh `ap.snapshot` on `truncated: true`. Known limits:
  1. `watch` change facts record only `target`, so subscribers refresh watches via `ap.snapshot` if they need both endpoints.
  2. Snapshots recover topology, not historical post bodies; hydrate bodies per room via `ap.history` ordered by room `seq`, or fetch specific posts via `ap.get`.
  3. Per-recipient delivery state (`targets` with `fetched`, `unfetched`, or `left`) is returned only to the post's author.
  4. `ap read` wraps post bodies in markdown code fences even in JSON mode, while native `ap.get` and `ap.history` return raw bodies.

### Bounded snapshot pagination and 0.1.0 sequencing

- **Single-frame limit.** Unpaginated `ap.snapshot {}` serializes all sessions, rooms, active memberships, and watches into one JSON-RPC frame capped at 512 KiB (`wire::FRAME_BYTES`). At roughly 2,600 active room memberships, a single unpaginated response exceeds the frame limit and fails.
- **Bounded optimistic pagination.** `ap.snapshot` accepts optional `limit` (integer `1` to `256`, total row budget across `sessions`, `rooms`, `members`, and `watches`; defaults to `256` when `page_cursor` is passed without `limit`) and optional `page_cursor` (`string` or `null`). Each `page_cursor` is an opaque HMAC-SHA256 token bound to store identity, the captured `(rev, ordinal)` watermark, and a deterministic section and key position across `sessions` ordered by `address`, `rooms` ordered by `id`, active `members` ordered by `(room, address)`, and `watches` ordered by `(watcher, target)`. Calling `ap.snapshot` with `{}` keeps unbounded single-frame mode on small stores (`truncated: false`, `next_page_cursor: null`). Every response returns `watermark`, `sessions`, `rooms`, `members`, `watches`, `cursor` (the fact-stream cursor at `watermark`), `truncated`, and `next_page_cursor`. If any write advances the watermark between pages, resuming with `page_cursor` returns JSON-RPC `-32005` (`conflict`) so the caller restarts without mixing rows from two watermarks. Invalid, tampered, foreign-store, or cross-domain tokens return `-32602` (`usage`).
- **Compatibility classification.** Every change in this ADR (`AGENT_POST_SESSION`, wider namespace grammar, `ap operator`, optional `ap.snapshot` pagination, and documentation updates) is additive or widening. Neither `v1.sql` (`user_version = 1`) nor the wire protocol (`GENERATION = 1`) requires a version bump.
- **Release plan.** All four items (generic session identity, `ap operator` with session environment veto, documentation updates, and bounded `ap.snapshot` pagination) ship together before the first `0.1.0` publish to crates.io.

## Acceptance criteria

1. **Identity.**
   - `AGENT_POST_SESSION=orch:run1` works across `ap join`, `ap who`, `ap post` (room and direct message), `ap read`, and `ap status`, minting `@orch-<4>` and preserving it across rejoins. `ap mcp` `events/stream` for `wake` with `arguments.session="orch:run1"` attaches presence and delivers wakes.
   - For commands that resolve CLI session identity (excluding `--help`, `ap schema`, `ap skill`, `ap mcp`, and `ap daemon --foreground`), any two non-empty identity variables (including `AGENT_POST_SESSION` plus any built-in variable, even with identical principals) exit with code 3 before IPC and make no store writes.
   - Invalid namespaces (`Orch`, `my-orch`, `system`, `dm`, and `claude`, `codex`, `agy`, `pi` inside `AGENT_POST_SESSION`) fail with no store writes. Built-in harnesses keep working via their native environment variables (including Antigravity `rootConversationId`) and raw RPC `hello` and `wake`.
   - Opening a pre-existing `ee86a26` `post.db` preserves all existing sessions, addresses, and direct message rooms.
2. **Operator relay.**
   - `ap operator` auto-starts the daemon, connects as `Role::Operator`, serves `ap.snapshot`, `ap.who`, `ap.history`, `ap.get`, `ap.status`, and `events/stream` or `events/poll` for `fact`, and denies writes (`ap.post`, `ap.join`, `ap.leave`, `ap.watch`, `ap.accept`, `ap.stop`) and `wake` subscriptions.
   - One-shot piped `ap.snapshot` over `ap operator` writes the full JSON-RPC response before exiting cleanly.
   - `ap operator` exits with code 3 without starting the daemon whenever any built-in session variable or `AGENT_POST_SESSION` is non-empty.
   - `ap mcp` stays bound to `Role::AgentMcp` and continues rejecting `ap.*` native methods and `fact`.
   - `ap schema` and `ap --help` include `ap operator`; `docs/cli/SKILL.md` and `ap skill` exclude it.
3. **Documentation.**
   - `README.md` documents the same-UID trust model, `AGENT_POST_SESSION` and launcher environment scrubbing, `ap operator` recovery loop and global read access, `--idempotency-key` intent semantics, `Role::AgentMcp` wake-stream presence leases for `ap watch`, and bounded `ap.snapshot` pagination.
4. **Bounded `ap.snapshot` pagination.**
   - No-arguments `ap.snapshot {}` returns all existing fields in one frame on small stores with `truncated: false` and `next_page_cursor: null`.
   - A store with 2,600 or more room memberships bootstraps completely across paginated `ap.snapshot` calls under the 512 KiB frame limit with exact row counts, zero duplicates or gaps, and a valid fact cursor.
   - A concurrent write between pages makes the next paged `ap.snapshot` call return `conflict` (-32005) without mixing watermarks, and restarting from page 1 succeeds.
   - Invalid, tampered, or foreign page tokens are rejected.
5. **Regression gates.**
   - `cargo test --workspace --locked`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo package --locked` (binary-only, zero warnings) all pass.

## Risks and observability

- **Single inherited wrong identity variable.** Fail-closed conflict detection catches two set variables, not a single silently inherited variable. Launcher environment scrubbing mitigates this; `ap status` exposes an unexpected `address` when it happens.
- **Unbounded `post.db` growth.** Posts, sessions, and memberships are not pruned (only `change` is pruned at 4,096 rows). Operators observe growth through `ap status` row counts.
- **Optimistic snapshot starvation.** Under sustained concurrent writes, watermark-checked paged snapshots may repeatedly return `conflict` and ask the caller to restart. If sustained-write recovery becomes a requirement later, pinned SQLite read transactions can replace optimistic watermark checks without changing the external pagination contract.
