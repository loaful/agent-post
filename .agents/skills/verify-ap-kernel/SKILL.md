---
name: verify-ap-kernel
description: "Formally model-check agent-post's core concurrency and state-machine promises (attention prefix monotonicity, leave/rejoin boundaries, departure notices, presence leases, optimistic paginated ap.snapshot + fact replay across change-journal pruning, and SEP-3415 stream cancellation fencing) using TLA+ / TLC. Use whenever changing src/kernel.rs, src/store.rs, src/store/query.rs, src/daemon.rs, src/daemon/events.rs, src/daemon/native.rs, src/cli/read.rs, src/cli.rs, or src/cli/output.rs."
---

# Verify the `agent-post` kernel

This skill checks two TLA+ models of the `agent-post` core state machines with TLC (`tla2tools.jar` 1.7.4 / TLC 2.19). Read every TLA+ result with the `/statechart` skill so invariant violations appear as shortest paths in plain English and passing runs render a readable state diagram.

- **Sync commit:** `3d1679e0fce23560d32116480b4b4c4480b9cc66`
- **Tool:** TLC (`tla2tools.jar` 1.7.4 / TLC 2.19) over Java 21+
- **Runner:** `./formal/verify.sh`

## 1. Check whether your change touches verified code

Run:

```sh
git diff --name-only 3d1679e0fce23560d32116480b4b4c4480b9cc66 -- \
  src/kernel.rs \
  src/store.rs \
  src/store/query.rs \
  src/daemon.rs \
  src/daemon/events.rs \
  src/daemon/native.rs \
  src/cli.rs \
  src/cli/read.rs \
  src/cli/output.rs
```

If any listed file changed, consult the coverage table below before running the models.

### Coverage record

| Model | File | Covered functions / SQL |
| --- | --- | --- |
| `formal/ApAttentionKernel.tla` | `src/kernel.rs` | `Position`, `accept_position`, `notice_due`, `in_attention` |
| `formal/ApAttentionKernel.tla` | `src/store.rs` | `Store::join`, `Store::leave`, `Store::watch`, `Store::post`, `Store::accept_authenticated_page`, `Store::attached`, `Store::detached`, `Store::boot`, `Store::depart_due`, `Mutation::change`, `Mutation::notice`, `Mutation::detach` |
| `formal/ApAttentionKernel.tla` | `src/store/query.rs` | `ATTENTION`, `AFTER`, `Store::unread`, `Store::peek_after`, `Store::get` (author `targets` delivery state) |
| `formal/ApAttentionKernel.tla` | `src/daemon.rs` | `Presence::online`, `Presence::attach`, `Presence::end_stream`, `Presence::expire`, `Hub::timers`, `Hub::disconnect`, `Hub::cancel`, `Hub::open` (`boot`) |
| `formal/ApAttentionKernel.tla` | `src/daemon/native.rs` | `Hub::native` (`ap.peek`, `ap.accept`) |
| `formal/ApAttentionKernel.tla` | `src/cli.rs`, `src/cli/read.rs`, `src/cli/output.rs` | `read::run`, `output::run` (stdout flush before accept), `Acceptance::commit` (retry on runtime fault) |
| `formal/ApOperatorRecovery.tla` | `src/store.rs` | `Mutation::change`, `Mutation::prune` (`RETENTION`), `Store::write` |
| `formal/ApOperatorRecovery.tla` | `src/store/query.rs` | `Store::snapshot_page`, `SnapshotCursor`, `SnapshotKey`, `head_in`, `Store::head`, `Store::floor`, `Store::facts` |
| `formal/ApOperatorRecovery.tla` | `src/daemon/native.rs` | `Hub::native` (`ap.snapshot`: `limit`, `page_cursor`, `next_page_cursor`, `truncated`, `cursor`) |
| `formal/ApOperatorRecovery.tla` | `src/daemon/events.rs` | `CursorCodec::issue_snapshot_page`, `CursorCodec::snapshot_page`, `CursorCodec::resolve`, `CursorCodec::poll`, `CursorCodec::batch`, `Fence::fresh`, `Fence::cancel`, `Fence::live` |
| `formal/ApOperatorRecovery.tla` | `src/daemon.rs` | `Hub::respond` (`events/stream`, `events/poll`), `Hub::cancel`, `Hub::flush`, `stream_frames`, `Channel::send`, `Outgoing::live_value`, `socket_task` (FIFO output drain) |

## 2. Promises checked (in plain words)

### `formal/ApAttentionKernel.tla` (`formal/ApAttentionKernel.cfg`)

- **`CursorMonotonic`**: A session's attention cursor never moves backward.
  - *Harm if broken:* Previously accepted posts reappear as unread and loop an agent.
- **`NoEligiblePostSkipped`**: A session's cursor never advances past an eligible post in its current room membership unless that post was emitted to the session, even under concurrent `ap read` calls, crashes between flush and accept, or out-of-order `ap.peek --cursor` tokens.
  - *Harm if broken:* An agent silently drops an unread mention and never knows work arrived.
- **`NoPreRejoinLeak`**: Posts committed before a session joined or rejoined a room never enter its attention set.
  - *Harm if broken:* Rejoining a room floods an agent with stale historical mentions or causes phantom departure alerts.
- **`NoticeSoundnessAndCompleteness`**: Every leave or disconnect notice mentions the exact set of current room members who are watching the subject or authored a post currently unread by the subject, never mentions the subject itself, and fires at most once per disconnect episode.
  - *Harm if broken:* Teammates miss a worker departure while waiting on a reply, or receive false/duplicate departure spam.
- **`PresenceAttachmentConsistency`**: The SQLite `attachment` table reports `connected` if and only if the daemon holds at least one live `AgentMcp` wake stream or unexpired poll lease (including across daemon restart `Store::boot`).
  - *Harm if broken:* Live workers are falsely announced as disconnected, or dead workers remain stuck as `connected` forever.
- **`DeliveryStateMatchesAttention`**: An author's `ap.get` delivery status (`unfetched`, `fetched`, `left`) matches the recipient's real attention eligibility and cursor state.
  - *Harm if broken:* A coordinator or peer thinks a message was fetched when it was skipped, or unfetched after the recipient left.

### `formal/ApOperatorRecovery.tla` (`formal/ApOperatorRecovery.cfg`)

- **`NoSilentGap`**: A synchronized operator using single-frame or paginated `ap.snapshot` plus `events/stream` or `events/poll` on `fact` never advances its cursor past a committed change that was neither in its snapshot nor delivered as a `fact` event; any pruning gap forces `truncated: true` first.
  - *Harm if broken:* An external orchestrator permanently misses a room join, leave, or post and drifts from reality.
- **`OperatorStateMatchesStoreAtCursor`**: Across multi-page `ap.snapshot` scans (with optimistic watermark conflict detection returning `-32005`) and subsequent `fact` replay, the operator's assembled topology matches the exact committed store state at its cursor and never mixes rows from two watermarks.
  - *Harm if broken:* A concurrent mutation mid-snapshot silently yields a torn topology where rows from before and after the write are stitched together under one cursor.
- **`PruneLogSound`**: `Mutation::prune` never empties a non-empty `change` log, never changes `Store::head`, and retains every change strictly newer than `floor`.
  - *Harm if broken:* `Store::head` resets to `(0, 0)` or a cursor at `floor` silently loses the next change.
- **`CursorWithinHead`**: The operator's cursor never advances beyond the store's committed `head`.
  - *Harm if broken:* Subsequent `events/poll` or `events/stream` calls falsely trigger `truncated: true` reset loops.
- **`NoStaleStreamFrame`**: Once `Hub::cancel` or `Hub::disconnect` cancels a stream's `Fence`, `socket_task` never writes a queued frame from that generation or writes an older generation after a newer generation reusing the same request ID.
  - *Harm if broken:* A multiplexed client mixes stale frames from a cancelled stream into a newly opened stream sharing the same request ID.
- **`AtMostOneLiveFence`**: At most one stream generation owns a live `Fence` for a given request ID at any instant.
  - *Harm if broken:* Two concurrent stream generations collide on the same subscription correlation ID.

## 3. Run the verification

First confirm that the TLA+ actions still match any Rust changes you made in covered files (see Section 5 if your change alters a transition). Then run:

```sh
./formal/verify.sh
```

To check a single model while iterating:

```sh
./formal/verify.sh ApAttentionKernel
./formal/verify.sh ApOperatorRecovery
```

After running TLC, invoke `/statechart` on the checked `.tla` and `.cfg` files so the user sees the shortest plain-English counterexample path on failure or the state flow on success.

## 4. Tell a real bug from a modeling error

When TLC reports an invariant violation:

1. Read the shortest counterexample trace with `/statechart` and translate each TLA+ step back to the Rust function named in its comment.
2. Replay the exact sequence against the real Rust code (write a minimal unit or integration test under `src/tests/` or `tests/`).
3. **If the Rust code reproduces the bad outcome:** you found a real bug. Keep the failing invariant intact and fix the Rust code (or report the finding with the exact repro if you are reviewing rather than editing). Never weaken an invariant to make TLC pass.
4. **If the Rust code rejects or prevents a step in the trace:** the TLA+ action was too permissive or out of sync with the Rust code. Tighten the TLA+ action to match the exact Rust guard, cite the `file:line`, and re-run `./formal/verify.sh`.

## 5. Update the models when a change is intended

If your change intentionally alters behavior in any covered file:

1. Update the corresponding action or invariant in `formal/ApAttentionKernel.tla` or `formal/ApOperatorRecovery.tla` so every indivisible TLA+ step still matches one indivisible Rust/SQLite step and every comment points to the real `file:line`.
2. Prove the updated check can still fail by temporarily mutating the guarded logic (negative control), verifying TLC catches it, and restoring the fix.
3. Run `./formal/verify.sh` and confirm all models pass with zero violations.
4. Only after confirming both models describe the code at the new commit, update the **Sync commit** at the top of this skill and the coverage table.

If several commits have landed without rechecking these models, use `/maintain-formal-verification-skill` to reconcile the specs with the current code.

## 6. Bounds and what is not covered

- **`ApAttentionKernel` bounds:** `Sessions = {"a", "b"}`, `Subject = "b"`, `Rooms = {"r1", "r2"}`, `MaxRev = 5`, `MaxPosts = 3`, `MaxPending = 2`, `MaxStreams = 2`. Presence lease transitions (`AttachStream`/`EndStream`/`AttachPoll`/`ExpirePoll`/`DepartDue`) are explored on `Subject` while both sessions join, leave, rejoin, post (including self-mentions), watch, and share rooms.
- **`ApOperatorRecovery` bounds:** `SnapKeys = {1, 2}` (bounded 1-row and full-store snapshot scans), `Retention = 2` (scaled from `4096`), `MaxBatch = 2` (scaled from `64`), `MaxQueue = 2` (scaled from `96`), `MaxRev = 3`, `MaxGen = 3`, with single- and multi-ordinal transactions and one operator stream slot reusing request ID 1.
- **Not covered by these models:**
  - Cryptographic HMAC-SHA256 authentication of cursors/tokens (`CursorCodec::mac`), Unix-socket `SO_PEERCRED` UID checks, and CLI identity environment variable resolution (`src/cli/identity.rs`).
  - SQLite WAL durability, `fullfsync`, `flock` daemon launch races (`src/runtime.rs`), and 512 KiB JSON-RPC frame size limits (`wire::FRAME_BYTES`).
  - Liveness / fairness properties (e.g., eventual wake delivery or optimistic paginated snapshot progress under continuous writes).
