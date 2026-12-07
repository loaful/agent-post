------------------------ MODULE ApOperatorRecovery ------------------------
(*
 * Formal TLA+ model of the agent-post operator recovery protocol,
 * bounded optimistic ap.snapshot pagination, change-journal pruning,
 * and SEP-3415 stream cancellation fencing.
 *
 * Mirrors the exact state machine at commit 3d1679e across:
 *   - src/store.rs         (Mutation::change, Mutation::prune, RETENTION)
 *   - src/store/query.rs   (Store::snapshot_page, SnapshotCursor, SnapshotKey,
 *                           Store::head, head_in, Store::floor, Store::facts)
 *   - src/daemon/native.rs (Hub::native ap.snapshot: limit, page_cursor,
 *                           next_page_cursor, truncated, cursor)
 *   - src/daemon/events.rs (CursorCodec::issue_snapshot_page/snapshot_page,
 *                           CursorCodec::resolve/poll/batch,
 *                           Fence::fresh/cancel/live)
 *   - src/daemon.rs        (Hub::respond events/stream|poll, Hub::cancel,
 *                           Hub::flush, stream_frames, Channel::send,
 *                           Outgoing::live_value, socket_task FIFO output)
 *)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    SnapKeys,       \* Ordered snapshot section/row keys, e.g. {1, 2}
    Retention,      \* Pruned change-table retention (scaled from 4096 to 2)
    MaxBatch,       \* Max facts per batch (scaled from 64 to 2)
    MaxQueue,       \* Bounded mpsc channel capacity (scaled from 96 to 2)
    MaxRev,         \* Upper bound on store transactions
    MaxGen          \* Upper bound on stream generations reusing one request ID

VARIABLES
    rev,            \* state.rev
    allChanges,     \* Ghost history: Seq of [pos, key] of every committed change
    changeLog,      \* SQLite change table: Seq of [pos, key] (pruned to Retention)
    storeSnap,      \* [SnapKeys -> Position]: live committed topology table
    floor,          \* state.(floor_rev, floor_ordinal)
    \* Operator client committed recovery state
    opBootstrapped, \* BOOLEAN: operator completed at least one snapshot scan
    opSynced,       \* BOOLEAN: TRUE unless truncated=true requires re-snapshot
    opCursor,       \* Position: operator's checkpointed fact cursor
    opState,        \* [SnapKeys -> Position]: operator's reconstructed topology
    opApplied,      \* Set of Position: all changes reflected in operator's state
    \* In-progress paginated ap.snapshot scan state (limit / page_cursor)
    snapInProgress, \* BOOLEAN: multi-page ap.snapshot awaiting next_page_cursor
    snapWm,         \* Position: watermark captured in page_cursor
    snapLastKey,    \* 0..MaxKey: SnapshotKey encoded in page_cursor
    snapAcc,        \* [SnapKeys -> Position]: partial rows accumulated so far
    \* Daemon stream state (one stream slot for request ID 1 on operator connection)
    streamOpen,     \* BOOLEAN: channel.streams contains id=1
    streamGen,      \* 0..MaxGen: current stream generation (0 if none opened yet)
    streamPos,      \* Position: Stream.position in Hub
    fenceLive,      \* [1..MaxGen -> BOOLEAN]: AtomicBool inside Fence per generation
    \* Bounded async mpsc queue between Hub and socket_task
    outgoing,       \* Seq of [kind, gen, pos, key, truncated]
    \* Client-observed stream ordering ghost state
    highestDeliveredGen, \* Nat: highest generation written to socket by socket_task
    staleFrameWritten    \* BOOLEAN: set TRUE if socket_task writes a fenced/out-of-order frame

vars == <<
    rev, allChanges, changeLog, storeSnap, floor,
    opBootstrapped, opSynced, opCursor, opState, opApplied,
    snapInProgress, snapWm, snapLastKey, snapAcc,
    streamOpen, streamGen, streamPos, fenceLive,
    outgoing, highestDeliveredGen, staleFrameWritten
>>

-----------------------------------------------------------------------------
(* Position and key helpers: mirrors src/kernel.rs Position Ord *)

Pos(r, o) == [rev |-> r, ord |-> o]
ZeroPos == Pos(0, 0)
PosLt(p, q) == p.rev < q.rev \/ (p.rev = q.rev /\ p.ord < q.ord)
PosLeq(p, q) == p = q \/ PosLt(p, q)

MaxKey == CHOOSE k \in SnapKeys : \A j \in SnapKeys : j <= k
ZeroSnap == [k \in SnapKeys |-> ZeroPos]

\* Mirrors src/store/query.rs:403-412 head_in / Store::head
HeadPos ==
    IF Len(changeLog) = 0 THEN ZeroPos ELSE changeLog[Len(changeLog)].pos

\* Mirrors src/store.rs:367-390 Mutation::prune
PruneFloor(log, curFloor) ==
    IF Len(log) > Retention
    THEN log[Len(log) - Retention].pos
    ELSE curFloor

PruneLog(log) ==
    IF Len(log) > Retention
    THEN SubSeq(log, Len(log) - Retention + 1, Len(log))
    ELSE log

\* Mirrors src/store/query.rs:370-383 Store::facts(after, limit)
FactsAfter(after) ==
    LET idxs == { i \in 1..Len(changeLog) : PosLt(after, changeLog[i].pos) }
    IN IF idxs = {} THEN << >>
       ELSE LET first == CHOOSE i \in idxs : \A j \in idxs : i <= j
            IN SubSeq(changeLog, first, Len(changeLog))

TakeUpTo(seq, k) ==
    IF Len(seq) <= k THEN seq ELSE SubSeq(seq, 1, k)

\* Ground-truth topology value of key k as of position wm (from ghost allChanges)
ExpectedKeyAt(k, wm) ==
    LET idxs == { i \in 1..Len(allChanges) :
                    allChanges[i].key = k /\ PosLeq(allChanges[i].pos, wm) }
    IN IF idxs = {} THEN ZeroPos
       ELSE LET last == CHOOSE i \in idxs : \A j \in idxs : j <= i
            IN allChanges[last].pos

\* Apply a sequence of fact entries to an operator topology map
RECURSIVE ApplyFacts(_, _)
ApplyFacts(state, seq) ==
    IF Len(seq) = 0 THEN state
    ELSE LET h == Head(seq)
         IN ApplyFacts([state EXCEPT ![h.key] = h.pos], Tail(seq))

-----------------------------------------------------------------------------
(* Initial state *)

Init ==
    /\ rev = 0
    /\ allChanges = << >>
    /\ changeLog = << >>
    /\ storeSnap = ZeroSnap
    /\ floor = ZeroPos
    /\ opBootstrapped = FALSE
    /\ opSynced = FALSE
    /\ opCursor = ZeroPos
    /\ opState = ZeroSnap
    /\ opApplied = {}
    /\ snapInProgress = FALSE
    /\ snapWm = ZeroPos
    /\ snapLastKey = 0
    /\ snapAcc = ZeroSnap
    /\ streamOpen = FALSE
    /\ streamGen = 0
    /\ streamPos = ZeroPos
    /\ fenceLive = [g \in 1..MaxGen |-> FALSE]
    /\ outgoing = << >>
    /\ highestDeliveredGen = 0
    /\ staleFrameWritten = FALSE

-----------------------------------------------------------------------------
(* Store commits + pruning *)

\* Single-change transaction mutating one topology key k (e.g. join, watch, attach)
\* Mirrors Store::write -> Mutation::change + Mutation::prune (src/store.rs:126-145, 337-390)
CommitSingle(k) ==
    /\ rev < MaxRev
    /\ LET newRev == rev + 1
           p == Pos(newRev, 1)
           entry == [pos |-> p, key |-> k]
           rawLog == Append(changeLog, entry)
       IN /\ rev' = newRev
          /\ allChanges' = Append(allChanges, entry)
          /\ storeSnap' = [storeSnap EXCEPT ![k] = p]
          /\ floor' = PruneFloor(rawLog, floor)
          /\ changeLog' = PruneLog(rawLog)
          /\ UNCHANGED <<opBootstrapped, opSynced, opCursor, opState, opApplied,
                         snapInProgress, snapWm, snapLastKey, snapAcc,
                         streamOpen, streamGen, streamPos, fenceLive,
                         outgoing, highestDeliveredGen, staleFrameWritten>>

\* Multi-ordinal transaction mutating both keys in one rev (e.g. leave+notice, depart_due)
CommitMulti ==
    /\ rev < MaxRev
    /\ LET newRev == rev + 1
           p1 == Pos(newRev, 1)
           p2 == Pos(newRev, 2)
           e1 == [pos |-> p1, key |-> 1]
           e2 == [pos |-> p2, key |-> 2]
           rawLog == changeLog \o <<e1, e2>>
       IN /\ rev' = newRev
          /\ allChanges' = allChanges \o <<e1, e2>>
          /\ storeSnap' = [k \in SnapKeys |-> IF k = 1 THEN p1 ELSE IF k = 2 THEN p2 ELSE storeSnap[k]]
          /\ floor' = PruneFloor(rawLog, floor)
          /\ changeLog' = PruneLog(rawLog)
          /\ UNCHANGED <<opBootstrapped, opSynced, opCursor, opState, opApplied,
                         snapInProgress, snapWm, snapLastKey, snapAcc,
                         streamOpen, streamGen, streamPos, fenceLive,
                         outgoing, highestDeliveredGen, staleFrameWritten>>

-----------------------------------------------------------------------------
(* Bounded optimistic paginated ap.snapshot *)
(* Mirrors Store::snapshot_page (src/store/query.rs:236-356) and            *)
(* Hub::native ap.snapshot (src/daemon/native.rs:280-308)                   *)

\* Page 1 of ap.snapshot(limit=lim, page_cursor=None).
\* lim = 1 -> bounded page (truncated=TRUE, issues next_page_cursor);
\* lim = MaxKey -> completes in a single frame (covers unpaged ap.snapshot {}).
SnapshotPage1(lim) ==
    /\ ~snapInProgress
    /\ LET wm == HeadPos
           endKey == IF lim < MaxKey THEN lim ELSE MaxKey
           pageRows == [k \in SnapKeys |-> IF k <= endKey THEN storeSnap[k] ELSE ZeroPos]
           truncated == endKey < MaxKey
       IN IF truncated
          THEN /\ snapInProgress' = TRUE
               /\ snapWm' = wm
               /\ snapLastKey' = endKey
               /\ snapAcc' = pageRows
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opSynced, opCursor, opState, opApplied,
                              streamOpen, streamGen, streamPos, fenceLive,
                              outgoing, highestDeliveredGen, staleFrameWritten>>
          ELSE LET covered == { allChanges[i].pos : i \in
                                { j \in 1..Len(allChanges) : PosLeq(allChanges[j].pos, wm) } }
               IN /\ opBootstrapped' = TRUE
                  /\ opSynced' = TRUE
                  /\ opCursor' = wm
                  /\ opState' = pageRows
                  /\ opApplied' = covered
                  /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                 snapInProgress, snapWm, snapLastKey, snapAcc,
                                 streamOpen, streamGen, streamPos, fenceLive,
                                 outgoing, highestDeliveredGen, staleFrameWritten>>

\* Continuation page of ap.snapshot(limit=1, page_cursor=next_page_cursor).
\* Enforces optimistic watermark check: cursor.watermark != watermark => Conflict (-32005).
SnapshotNextPage ==
    /\ snapInProgress
    /\ LET wm == HeadPos
       IN IF snapWm # wm
          THEN \* Conflict (-32005): store changed mid-scan; caller must restart from page 1
               /\ snapInProgress' = FALSE
               /\ snapWm' = ZeroPos
               /\ snapLastKey' = 0
               /\ snapAcc' = ZeroSnap
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opSynced, opCursor, opState, opApplied,
                              streamOpen, streamGen, streamPos, fenceLive,
                              outgoing, highestDeliveredGen, staleFrameWritten>>
          ELSE LET nextKey == snapLastKey + 1
                   merged == [snapAcc EXCEPT ![nextKey] = storeSnap[nextKey]]
                   truncated == nextKey < MaxKey
               IN IF truncated
                  THEN /\ snapLastKey' = nextKey
                       /\ snapAcc' = merged
                       /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                      opBootstrapped, opSynced, opCursor, opState, opApplied,
                                      snapInProgress, snapWm,
                                      streamOpen, streamGen, streamPos, fenceLive,
                                      outgoing, highestDeliveredGen, staleFrameWritten>>
                  ELSE \* Final page complete at consistent watermark snapWm
                       LET covered == { allChanges[i].pos : i \in
                                        { j \in 1..Len(allChanges) : PosLeq(allChanges[j].pos, snapWm) } }
                       IN /\ snapInProgress' = FALSE
                          /\ snapWm' = ZeroPos
                          /\ snapLastKey' = 0
                          /\ snapAcc' = ZeroSnap
                          /\ opBootstrapped' = TRUE
                          /\ opSynced' = TRUE
                          /\ opCursor' = snapWm
                          /\ opState' = merged
                          /\ opApplied' = covered
                          /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                         streamOpen, streamGen, streamPos, fenceLive,
                                         outgoing, highestDeliveredGen, staleFrameWritten>>

-----------------------------------------------------------------------------
(* Operator events/poll(name="fact") *)
(* Mirrors CursorCodec::resolve + batch + poll (src/daemon/events.rs:227-440) *)

OperatorPoll(lim) ==
    /\ opBootstrapped
    /\ opSynced
    /\ ~snapInProgress
    /\ LET head == HeadPos
           resolveTrunc == PosLt(opCursor, floor) \/ PosLt(head, opCursor)
           resolvedPos == IF resolveTrunc THEN head ELSE opCursor
           batchTrunc == PosLt(resolvedPos, floor)
           reset == resolveTrunc \/ batchTrunc
       IN IF reset
          THEN /\ opSynced' = FALSE
               /\ opCursor' = head
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opState, opApplied,
                              snapInProgress, snapWm, snapLastKey, snapAcc,
                              streamOpen, streamGen, streamPos, fenceLive,
                              outgoing, highestDeliveredGen, staleFrameWritten>>
          ELSE LET avail == FactsAfter(resolvedPos)
                   more == Len(avail) > lim
                   taken == TakeUpTo(avail, lim)
                   nextPos == IF more THEN taken[Len(taken)].pos ELSE head
                   gained == { taken[i].pos : i \in 1..Len(taken) }
               IN /\ opCursor' = nextPos
                  /\ opState' = ApplyFacts(opState, taken)
                  /\ opApplied' = opApplied \cup gained
                  /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                 opBootstrapped, opSynced,
                                 snapInProgress, snapWm, snapLastKey, snapAcc,
                                 streamOpen, streamGen, streamPos, fenceLive,
                                 outgoing, highestDeliveredGen, staleFrameWritten>>

-----------------------------------------------------------------------------
(* SEP-3415 events/stream + Fence cancellation + Hub::flush + socket_task *)

\* Operator opens events/stream(name="fact", cursor=opCursor) on request ID 1
\* Mirrors Hub::respond (src/daemon.rs:370-388) + Channel::send (src/daemon.rs:121-127)
OpenStream ==
    /\ opBootstrapped
    /\ opSynced
    /\ ~snapInProgress
    /\ ~streamOpen
    /\ streamGen < MaxGen
    /\ LET g == streamGen + 1
           head == HeadPos
           trunc == PosLt(opCursor, floor) \/ PosLt(head, opCursor)
           pos == IF trunc THEN head ELSE opCursor
           activeFrame == [kind |-> "active", gen |-> g, pos |-> pos, key |-> 0, truncated |-> trunc]
       IN IF Len(outgoing) < MaxQueue
          THEN /\ streamOpen' = TRUE
               /\ streamGen' = g
               /\ streamPos' = pos
               /\ fenceLive' = [fenceLive EXCEPT ![g] = TRUE]
               /\ outgoing' = Append(outgoing, activeFrame)
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opSynced, opCursor, opState, opApplied,
                              snapInProgress, snapWm, snapLastKey, snapAcc,
                              highestDeliveredGen, staleFrameWritten>>
          ELSE \* Channel::send sets broken=true -> Hub::flush calls disconnect()
               /\ streamOpen' = FALSE
               /\ streamGen' = g
               /\ fenceLive' = [fenceLive EXCEPT ![g] = FALSE]
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opSynced, opCursor, opState, opApplied,
                              snapInProgress, snapWm, snapLastKey, snapAcc,
                              streamPos, outgoing, highestDeliveredGen, staleFrameWritten>>

\* Hub::flush -> stream_frames pushes next batch for the active stream
\* Mirrors src/daemon.rs:416-478, src/daemon/events.rs:388-440
HubFlush ==
    /\ streamOpen
    /\ PosLt(streamPos, HeadPos)
    /\ LET head == HeadPos
       IN IF PosLt(streamPos, floor)
          THEN LET frame == [kind |-> "active", gen |-> streamGen, pos |-> head, key |-> 0, truncated |-> TRUE]
               IN IF Len(outgoing) < MaxQueue
                  THEN /\ streamPos' = head
                       /\ outgoing' = Append(outgoing, frame)
                       /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                      opBootstrapped, opSynced, opCursor, opState, opApplied,
                                      snapInProgress, snapWm, snapLastKey, snapAcc,
                                      streamOpen, streamGen, fenceLive,
                                      highestDeliveredGen, staleFrameWritten>>
                  ELSE /\ streamOpen' = FALSE
                       /\ fenceLive' = [fenceLive EXCEPT ![streamGen] = FALSE]
                       /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                      opBootstrapped, opSynced, opCursor, opState, opApplied,
                                      snapInProgress, snapWm, snapLastKey, snapAcc,
                                      streamGen, streamPos, outgoing,
                                      highestDeliveredGen, staleFrameWritten>>
          ELSE LET avail == FactsAfter(streamPos)
                   more == Len(avail) > MaxBatch
                   taken == TakeUpTo(avail, MaxBatch)
                   nextPos == IF more THEN taken[Len(taken)].pos ELSE head
                   frames == [i \in 1..Len(taken) |->
                                [kind |-> "event", gen |-> streamGen,
                                 pos |-> taken[i].pos, key |-> taken[i].key, truncated |-> FALSE]]
               IN IF Len(outgoing) + Len(frames) <= MaxQueue
                  THEN /\ streamPos' = nextPos
                       /\ outgoing' = outgoing \o frames
                       /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                      opBootstrapped, opSynced, opCursor, opState, opApplied,
                                      snapInProgress, snapWm, snapLastKey, snapAcc,
                                      streamOpen, streamGen, fenceLive,
                                      highestDeliveredGen, staleFrameWritten>>
                  ELSE \* Backpressure overflow -> channel.broken -> Hub::disconnect!
                       LET space == MaxQueue - Len(outgoing)
                           prefix == TakeUpTo(frames, space)
                       IN /\ streamOpen' = FALSE
                          /\ streamPos' = nextPos
                          /\ fenceLive' = [fenceLive EXCEPT ![streamGen] = FALSE]
                          /\ outgoing' = outgoing \o prefix
                          /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                         opBootstrapped, opSynced, opCursor, opState, opApplied,
                                         snapInProgress, snapWm, snapLastKey, snapAcc,
                                         streamGen, highestDeliveredGen, staleFrameWritten>>

\* Client sends notifications/cancelled -> Hub::cancel removes stream & cancels Fence
\* Mirrors src/daemon.rs:394-414
HubCancel ==
    /\ streamOpen
    /\ streamOpen' = FALSE
    /\ fenceLive' = [fenceLive EXCEPT ![streamGen] = FALSE]
    /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                   opBootstrapped, opSynced, opCursor, opState, opApplied,
                   snapInProgress, snapWm, snapLastKey, snapAcc,
                   streamGen, streamPos, outgoing, highestDeliveredGen, staleFrameWritten>>

\* socket_task output loop checks Outgoing::live_value(), drops fenced frames,
\* and delivers live frames to the operator client.
\* Mirrors src/daemon.rs:134-141, 541-555
SocketDeliver ==
    /\ Len(outgoing) > 0
    /\ LET frame == Head(outgoing)
           rest == Tail(outgoing)
       IN IF ~fenceLive[frame.gen]
          THEN /\ outgoing' = rest
               /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                              opBootstrapped, opSynced, opCursor, opState, opApplied,
                              snapInProgress, snapWm, snapLastKey, snapAcc,
                              streamOpen, streamGen, streamPos, fenceLive,
                              highestDeliveredGen, staleFrameWritten>>
          ELSE LET outOfOrder == frame.gen < highestDeliveredGen
                   cancelled == ~fenceLive[frame.gen]
                   newHighest == IF frame.gen > highestDeliveredGen
                                 THEN frame.gen ELSE highestDeliveredGen
               IN /\ outgoing' = rest
                  /\ highestDeliveredGen' = newHighest
                  /\ staleFrameWritten' = (staleFrameWritten \/ outOfOrder \/ cancelled)
                  /\ IF frame.kind = "active"
                     THEN IF frame.truncated
                          THEN /\ opSynced' = FALSE
                               /\ opCursor' = frame.pos
                               /\ UNCHANGED <<opState, opApplied>>
                          ELSE UNCHANGED <<opSynced, opCursor, opState, opApplied>>
                     ELSE \* frame.kind = "event": operator applies only if synchronized and pos > opCursor
                          IF opSynced /\ PosLt(opCursor, frame.pos)
                          THEN /\ opCursor' = frame.pos
                               /\ opState' = [opState EXCEPT ![frame.key] = frame.pos]
                               /\ opApplied' = opApplied \cup {frame.pos}
                               /\ UNCHANGED opSynced
                          ELSE UNCHANGED <<opSynced, opCursor, opState, opApplied>>
                  /\ UNCHANGED <<rev, allChanges, changeLog, storeSnap, floor,
                                 opBootstrapped, snapInProgress, snapWm, snapLastKey, snapAcc,
                                 streamOpen, streamGen, streamPos, fenceLive>>

BoundReached ==
    /\ rev >= MaxRev
    /\ Len(outgoing) = 0
    /\ ~streamOpen
    /\ ~snapInProgress
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
(* Next-state relation: every disjunct is a named action *)

Next ==
    \/ \E k \in SnapKeys : CommitSingle(k)
    \/ CommitMulti
    \/ \E lim \in {1, MaxKey} : SnapshotPage1(lim)
    \/ SnapshotNextPage
    \/ \E lim \in {1, MaxBatch} : OperatorPoll(lim)
    \/ OpenStream
    \/ HubFlush
    \/ HubCancel
    \/ SocketDeliver
    \/ BoundReached

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Invariants *)

\* 1. Synchronized operator never advances cursor past a committed change
\*    that was neither covered by its snapshot nor delivered as a fact event.
NoSilentGap ==
    opSynced =>
        \A i \in 1..Len(allChanges) :
            PosLeq(allChanges[i].pos, opCursor) => allChanges[i].pos \in opApplied

\* 2. Operator's reconstructed topology across paginated ap.snapshot + fact replay
\*    matches the exact committed store state at opCursor (never torn across watermarks).
OperatorStateMatchesStoreAtCursor ==
    opSynced =>
        \A k \in SnapKeys : opState[k] = ExpectedKeyAt(k, opCursor)

\* 3. Pruning never loses a change strictly after floor, and never empties a non-empty log.
PruneLogSound ==
    /\ (Len(allChanges) > 0 => Len(changeLog) > 0 /\ HeadPos = allChanges[Len(allChanges)].pos)
    /\ \A i \in 1..Len(allChanges) :
            PosLt(floor, allChanges[i].pos) =>
                \E j \in 1..Len(changeLog) : changeLog[j] = allChanges[i]

\* 4. Operator cursor never exceeds committed store head.
CursorWithinHead ==
    PosLeq(opCursor, HeadPos)

\* 5. SEP-3415 stream cancellation fence: socket_task never writes a cancelled frame
\*    or a frame from an earlier generation after a newer generation on the same request ID.
NoStaleStreamFrame ==
    ~staleFrameWritten

\* 6. At most one generation's fence is live at any instant for a given request ID.
AtMostOneLiveFence ==
    Cardinality({ g \in 1..MaxGen : fenceLive[g] }) <= 1

=============================================================================
