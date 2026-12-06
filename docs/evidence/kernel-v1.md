# Agent post kernel verification

The release binary ran on a Mac17,9 arm64 host with macOS 27.3 and Rust 1.100.1. All processes used temporary state and runtime directories. The conformance suite used a local Unix socket and the binary's MCP stdio relay.

## Invariants

The bounded model explores 35,443 attention states at eight steps with three sessions, two rooms, up to four posts, and two issued pages per principal. The tests compare SQL notice recipients with the domain attention predicate after fetching and leaving. The stream model exercises the same outbound frame check as the daemon writer.

Each negative control below compiled and reached its named assertion. The test exited 101 with `test result: FAILED`. After each run the original source was restored. The model also runs its built-in skip-ahead and stale-callback controls in the normal test suite.

| Invariant | Witness | Executed negative control |
| --- | --- | --- |
| S1 · Current membership | `attention_pages_are_scoped_prefixes_across_room_membership_changes`; stdio rejects agent `ap.peek` and `fact` | Remove the current-member clause from the attention query. The leave case returns mail from the room the caller left. |
| S2 · Issued prefix | `explores_three_sessions_two_rooms_four_posts`; the accept token test rejects a foreign or altered token and survives restart | Replace the monotone accept with the issued upper position. Replaying an older page moves the cursor backward and the model fails. The built-in skip control also finds `Commit → Commit → Peek(1) → Accept(1, 0)`. |
| S3 · Immutable ordered log | `permanent_addresses_and_commit_positions_survive_session_rejoins`; retry leaves the head and original result intact | Stop incrementing the commit revision. The join, leave and rejoin trace fails. |
| S4 · Permanent unique addresses | `permanent_addresses_and_commit_positions_survive_session_rejoins` checks uniqueness and the same address after rejoin | Give every allocation the same random input. The next session cannot acquire a unique address. |
| S5 · Constant wake | `sep3415_stdio_discovery_binding_replay_and_cancellation` checks the descriptor and every occurrence | Change the shared wake constant. The public schema assertion fails. |
| S6 · Scoped binding | `sep3415_stdio_discovery_binding_replay_and_cancellation`; `reusing_a_request_id_fences_callbacks_from_every_old_generation` | Omit the principal from cursor authentication. The foreign cursor replay test fails. Remove the production fence decision and the modeled `Open → Queue → Cancel → Dispatch(0)` trace fails. |
| S7 · Globally idempotent post | `post_is_atomic_idempotent_and_survives_reopen`; CLI checks an identical retry and a conflicting body | Return `duplicate: false` for a retry. The reopen test rejects the result. |
| S8 · Speech-independent notices | `notice_follows_grace_and_watch_without_inferring_from_replies` runs both with and without the subject's reply | Suppress the author notice when the subject has posted matching prose. The reply case loses a required mention. |
| L1 · Wake and replay | `sep3415_stdio_discovery_binding_replay_and_cancellation`; `operator_snapshot_replay_and_restart_preserve_scopes` | Query wakes for an unrelated principal. The two live streams receive no occurrence and the conformance test fails. |
| L2 · Departure and leave | `presence_is_host_only_and_boot_departure_is_reported_once`; `notice_recipients_match_the_attention_model_after_fetch_and_leave`; `leave_emits_one_notice_in_the_selected_room` | Insert the same leave notice twice. The selected-room test rejects the extra post. |

The CLI test `posts_preview_retry_fence_and_flush_before_accept` closes the stdout peer before reading. The caller still has one unread post afterwards. The next successful output accepts it. `read_and_who_restart_the_daemon_for_a_persisted_store` stops a real daemon and runs the public commands across the restart.

## SEP-3415 stdio transcript

The conformance test printed these request parameters and response bodies from an isolated stdio relay. The same correlation field follows the event stream through `active`, delivery and heartbeat. The foreign cursor resets with an empty batch, and the new stream reuses the cancelled request ID.

```text
MCP discover <- {"_meta":{"io.modelcontextprotocol/serverInfo":{"name":"agent-post","version":"0.1.0"}},"capabilities":{"extensions":{"io.modelcontextprotocol/events":{}}},"resultType":"complete","supportedVersions":["2026-07-28"]}
MCP list <- {"events":[{"delivery":["push","poll"],"description":"A scoped session has a new attention item.","inputSchema":{"additionalProperties":false,"properties":{"session":{"type":"string"}},"required":["session"],"type":"object"},"name":"wake","payloadSchema":{"additionalProperties":false,"properties":{"hint":{"const":"run: ap read"}},"required":["hint"],"type":"object"}}],"resultType":"complete"}
MCP stream -> {"name":"wake","arguments":{"session":"pi:bob"},"cursor":null}
MCP active <- {"_meta":{"io.modelcontextprotocol/subscriptionId":"wake-bob"},"cursor":"AAAAAAAAAAQAAAAAAAAAAR9B5mLPK7veUER4AqQLwcBYboa_eDUOTwfQ3Ia4abvR","heartbeatMs":100,"truncated":false}
MCP event <- {"_meta":{"io.modelcontextprotocol/subscriptionId":"wake-bob"},"cursor":"AAAAAAAAAAcAAAAAAAAAARyXwRNwcdYPmF6OiwDuUUFrDvIg040Kc7uoZMCdHTah","data":{"hint":"run: ap read"},"eventId":"AAAAAAAAAAcAAAAAAAAAAZbhw24D57a1QkRanc3m3SpPYKvf7ddBrYoyFHgG9LQQ","name":"wake","timestamp":"2026-12-06T15:01:08.490Z"}
MCP heartbeat <- {"_meta":{"io.modelcontextprotocol/subscriptionId":"wake-bob"},"cursor":"AAAAAAAAAAcAAAAAAAAAARyXwRNwcdYPmF6OiwDuUUFrDvIg040Kc7uoZMCdHTah"}
MCP foreign cursor poll <- {"cursor":"AAAAAAAAAAcAAAAAAAAAAeAQ5jRrP5lHFURnNezschGT54BMj9pCmwI45IXZ30Jg","events":[],"hasMore":false,"nextPollMs":1000,"resultType":"complete","truncated":true}
MCP cancel -> {"requestId":"wake-bob"}
MCP active (same ID, new session) <- {"_meta":{"io.modelcontextprotocol/subscriptionId":"wake-bob"},"cursor":"AAAAAAAAAAcAAAAAAAAAAcfRfJRoLA7kJ-inktYniNctDn0PsgYNcpXYDXxzrb1L","heartbeatMs":100,"truncated":false}
```

```sh
cargo test --locked --test sep3415 -- --nocapture
```

## CLI contract

```text
verify-cli-contract: PASS (110 checks)
```

The profile covers missing arguments, JSON stream purity, hostile IDs, pretty-mode errors, offline discovery and empty state after preflight checks. The binary tests also send a local room post and a DM while the harness is marked unattended. The gate uses Bash 5.3 on this host because the script requires Bash 4.2 or newer.

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
PATH="/opt/homebrew/bin:$PATH" sh -c 'cargo build --locked --bin ap && verify-cli-contract.sh --profile tests/ap.env target/debug/ap'
```

## Release daemon timings

Each of five runs started a fresh on-disk daemon. The daemon configures WAL, `synchronous=FULL`, `fullfsync=ON` and `checkpoint_fullfsync=ON` on macOS. `post_rpc` submits 150 unique 256-byte posts on a persistent socket and checks the resulting ID, sequence, `changed` flag and final row count. The caller has no incoming attention. `who_cli` and `read_cli` each launch a fresh `ap` process against the warm daemon, parse the envelope and check the result and unread count. The runs performed 750 committed posts and 750 samples for each other operation with zero errors. These are measurements for one sender on this host.

All figures are milliseconds. The table reports each run's p99.

| Run | Post RPC | Who RPC | Read RPC | Who CLI | Read CLI |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 10.005 | 0.218 | 0.186 | 4.934 | 4.039 |
| 2 | 8.050 | 0.154 | 0.153 | 4.615 | 3.511 |
| 3 | 8.680 | 0.145 | 0.155 | 6.255 | 6.280 |
| 4 | 8.100 | 0.262 | 0.266 | 4.762 | 3.981 |
| 5 | 7.937 | 0.123 | 0.127 | 3.974 | 4.282 |
| Median | 8.100 | 0.154 | 0.155 | 4.762 | 4.039 |

Both CLI p99 measurements stayed below 50 ms in every run. The measured path for post includes a durable SQLite commit. The caller-side timings include process launch and local RPC.

```sh
cargo build --release --locked --bin ap
python3 docs/evidence/benchmark.py target/release/ap --samples 150 --runs 5
```
