------------------------- MODULE ApAttentionKernel -------------------------
(*
 * Formal TLA+ model of the agent-post attention, membership, presence,
 * and departure-notice kernel.
 *
 * Mirrors the exact transactional state machine at commit 3d1679e across:
 *   - src/kernel.rs        (Position, accept_position, notice_due, in_attention)
 *   - src/store.rs         (join, leave, watch, post, accept_authenticated_page,
 *                           attached, detached, boot, depart_due, change, notice)
 *   - src/store/query.rs   (ATTENTION, AFTER, unread, peek_after, get targets)
 *   - src/daemon.rs        (Presence::online/attach/end_stream/expire, Hub::timers)
 *   - src/daemon/native.rs (ap.peek, ap.accept)
 *   - src/cli/read.rs, src/cli.rs, src/cli/output.rs (flush-then-accept + retry)
 *)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Sessions,       \* e.g. {"a", "b"}
    Subject,        \* Session whose presence/multi-read interleavings are explored ("b")
    Rooms,          \* e.g. {"r1", "r2"}
    MaxRev,         \* Upper bound on state.rev
    MaxPosts,       \* Upper bound on total posts (user + system notices)
    MaxPending,     \* Upper bound on concurrent in-flight CLI ap read calls for Subject
    MaxStreams      \* Upper bound on concurrent AgentMcp wake streams for Subject

VARIABLES
    rev,            \* state.rev (Nat)
    posts,          \* Seq of [room, pos, author, mentions, isNotice]
    activeJoin,     \* [Rooms -> [Sessions -> Nat]] (0 = not member; >0 = joined_rev)
    pastMembers,    \* Set of [room, session, joined, left] (closed member rows)
    cursor,         \* [Sessions -> [rev, ord]] (cursor table)
    watches,        \* Subset of Sessions \X Sessions (watch table)
    attState,       \* {"unknown", "connected", "detached", "departed"} for Subject
    graceDue,       \* BOOLEAN (kernel::notice_due elapsed for Subject)
    streamCount,    \* 0..MaxStreams (Presence.streams refcount for Subject)
    pollActive,     \* BOOLEAN (Presence.polls lease active for Subject)
    pendingReads,   \* Set of [lower, upper, items, flushed] (in-flight ap read for Subject)
    pageTokens,     \* Set of [lower, upper, items] (ap.peek --cursor tokens for Subject)
    emitted,        \* [Sessions -> Set of [rev, ord]] (posts flushed/delivered to session)
    cursorRegressed,\* BOOLEAN: set TRUE if any accept ever decreases cursor
    noticeViolation,\* BOOLEAN: set TRUE if Mutation::notice SQL diverges from spec
    disconnectCount \* Nat: disconnect notices emitted in current disconnect episode

vars == <<
    rev, posts, activeJoin, pastMembers, cursor, watches,
    attState, graceDue, streamCount, pollActive, pendingReads, pageTokens,
    emitted, cursorRegressed, noticeViolation, disconnectCount
>>

-----------------------------------------------------------------------------
(* Position helpers: mirrors src/kernel.rs Position Ord *)

Pos(r, o) == [rev |-> r, ord |-> o]
ZeroPos == Pos(0, 0)
PosLt(p, q) == p.rev < q.rev \/ (p.rev = q.rev /\ p.ord < q.ord)
PosLeq(p, q) == p = q \/ PosLt(p, q)
PosMax(p, q) == IF PosLeq(p, q) THEN q ELSE p

-----------------------------------------------------------------------------
(* Attention & delivery helpers: mirrors src/store/query.rs ATTENTION / AFTER *)

Eligible(s, p) ==
    /\ s \in p.mentions
    /\ activeJoin[p.room][s] > 0
    /\ activeJoin[p.room][s] <= p.pos.rev

AttentionIndicesAfter(s, lower) ==
    { i \in 1..Len(posts) : Eligible(s, posts[i]) /\ PosLt(lower, posts[i].pos) }

\* Select up to k earliest indices (posts is strictly ordered by pos)
MinKIndices(S, k) ==
    { i \in S : Cardinality({ j \in S : j < i }) < k }

MaxIndex(S) ==
    CHOOSE i \in S : \A j \in S : j <= i

SubjectOnline == streamCount > 0 \/ pollActive

\* Mirrors src/store/query.rs:130-136 Store::get author target delivery state
DeliveryState(p, s) ==
    IF activeJoin[p.room][s] = 0 \/ activeJoin[p.room][s] > p.pos.rev
    THEN "left"
    ELSE IF PosLeq(p.pos, cursor[s])
         THEN "fetched"
         ELSE "unfetched"

\* Mirrors src/store.rs:559-568 Mutation::notice SQL verbatim
NoticeRecipientsSQL(subject, room, stateRev, curActiveJoin, curPastMembers) ==
    LET UnfetchedAuthors ==
        { posts[i].author : i \in { idx \in 1..Len(posts) :
            /\ posts[idx].room = room
            /\ subject \in posts[idx].mentions
            /\ PosLt(cursor[subject], posts[idx].pos)
            /\ ( (curActiveJoin[room][subject] > 0 /\ curActiveJoin[room][subject] <= posts[idx].pos.rev)
                 \/ (\E m \in curPastMembers :
                        /\ m.room = room
                        /\ m.session = subject
                        /\ m.left = stateRev
                        /\ m.joined <= posts[idx].pos.rev) )
        } }
        Watchers == { w \in Sessions : <<w, subject>> \in watches }
    IN { c \in (UnfetchedAuthors \cup Watchers) \cap Sessions :
            c # subject /\ curActiveJoin[room][c] > 0 }

\* Pure semantic specification of who SHOULD be notified when subject leaves/departs room
ExpectedNoticeRecipients(subject, room) ==
    LET PreDepartureUnfetchedAuthors ==
        { posts[i].author : i \in { idx \in 1..Len(posts) :
            /\ posts[idx].room = room
            /\ Eligible(subject, posts[idx])
            /\ PosLt(cursor[subject], posts[idx].pos)
        } }
        Watchers == { w \in Sessions : <<w, subject>> \in watches }
    IN { c \in (PreDepartureUnfetchedAuthors \cup Watchers) \cap Sessions :
            c # subject /\ activeJoin[room][c] > 0 }

\* Mirrors src/kernel.rs:181-189 kernel::accept_position
AcceptAllowed(current, lower, upper) ==
    PosLeq(lower, upper) /\ PosLeq(lower, current)

-----------------------------------------------------------------------------
(* Initial state: "a" in all rooms, Subject ("b") in "r1" at rev 1 *)

Init ==
    /\ rev = 1
    /\ posts = << >>
    /\ activeJoin = [r \in Rooms |->
            [s \in Sessions |-> IF s # Subject \/ r = "r1" THEN 1 ELSE 0]]
    /\ pastMembers = {}
    /\ cursor = [s \in Sessions |-> ZeroPos]
    /\ watches = {}
    /\ attState = "unknown"
    /\ graceDue = FALSE
    /\ streamCount = 0
    /\ pollActive = FALSE
    /\ pendingReads = {}
    /\ pageTokens = {}
    /\ emitted = [s \in Sessions |-> {}]
    /\ cursorRegressed = FALSE
    /\ noticeViolation = FALSE
    /\ disconnectCount = 0

-----------------------------------------------------------------------------
(* Store mutations *)

\* Store::join (src/store.rs:147-170)
Join(s, r) ==
    /\ rev < MaxRev
    /\ activeJoin[r][s] = 0
    /\ LET newRev == rev + 1
       IN /\ rev' = newRev
          /\ activeJoin' = [activeJoin EXCEPT ![r][s] = newRev]
          /\ UNCHANGED <<posts, pastMembers, cursor, watches, attState, graceDue,
                         streamCount, pollActive, pendingReads, pageTokens,
                         emitted, cursorRegressed, noticeViolation, disconnectCount>>

\* Store::leave + Mutation::notice in one transaction (src/store.rs:172-191, 558-585)
Leave(s, r) ==
    /\ rev < MaxRev
    /\ Len(posts) < MaxPosts
    /\ activeJoin[r][s] > 0
    /\ LET newRev == rev + 1
           newActive == [activeJoin EXCEPT ![r][s] = 0]
           closedRow == [room |-> r, session |-> s, joined |-> activeJoin[r][s], left |-> newRev]
           newPast == pastMembers \cup {closedRow}
           actual == NoticeRecipientsSQL(s, r, newRev, newActive, newPast)
           expected == ExpectedNoticeRecipients(s, r)
           bad == actual # expected \/ s \in actual
           noticePost == [room |-> r, pos |-> Pos(newRev, 2), author |-> "system",
                          mentions |-> actual, isNotice |-> TRUE]
       IN /\ rev' = newRev
          /\ activeJoin' = newActive
          /\ pastMembers' = newPast
          /\ posts' = Append(posts, noticePost)
          /\ noticeViolation' = (noticeViolation \/ bad)
          /\ UNCHANGED <<cursor, watches, attState, graceDue, streamCount, pollActive,
                         pendingReads, pageTokens, emitted, cursorRegressed, disconnectCount>>

\* Store::watch (src/store.rs:193-211)
WatchToggle(w, t, off) ==
    /\ rev < MaxRev
    /\ w # t
    /\ IF off
       THEN /\ <<w, t>> \in watches
            /\ watches' = watches \ {<<w, t>>}
       ELSE /\ <<w, t>> \notin watches
            /\ \E r \in Rooms : activeJoin[r][w] > 0 /\ activeJoin[r][t] > 0
            /\ watches' = watches \cup {<<w, t>>}
    /\ rev' = rev + 1
    /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, attState, graceDue,
                   streamCount, pollActive, pendingReads, pageTokens,
                   emitted, cursorRegressed, noticeViolation, disconnectCount>>

\* Store::post (src/store.rs:213-235, 466-556)
Post(author, r, recipients) ==
    /\ rev < MaxRev
    /\ Len(posts) < MaxPosts
    /\ activeJoin[r][author] > 0
    /\ recipients # {}
    /\ \A m \in recipients : activeJoin[r][m] > 0
    /\ LET newRev == rev + 1
           newPost == [room |-> r, pos |-> Pos(newRev, 1), author |-> author,
                       mentions |-> recipients, isNotice |-> FALSE]
       IN /\ rev' = newRev
          /\ posts' = Append(posts, newPost)
          /\ UNCHANGED <<activeJoin, pastMembers, cursor, watches, attState, graceDue,
                         streamCount, pollActive, pendingReads, pageTokens,
                         emitted, cursorRegressed, noticeViolation, disconnectCount>>

-----------------------------------------------------------------------------
(* Attention read & peek protocol: ap.peek -> flush -> ap.accept *)

\* CLI ap read step 1 for Subject: calls ap.peek(limit, cursor=None)
\* Mirrors src/cli/read.rs:62, src/store/query.rs:49-75
ReadPeek(lim) ==
    /\ Cardinality(pendingReads) < MaxPending
    /\ LET lower == cursor[Subject]
           avail == AttentionIndicesAfter(Subject, lower)
       IN /\ avail # {}
          /\ LET chosen == MinKIndices(avail, lim)
                 upper == posts[MaxIndex(chosen)].pos
                 itemPos == { posts[i].pos : i \in chosen }
                 entry == [lower |-> lower, upper |-> upper, items |-> itemPos, flushed |-> FALSE]
             IN /\ entry \notin pendingReads
                /\ pendingReads' = pendingReads \cup {entry}
                /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                               attState, graceDue, streamCount, pollActive,
                               pageTokens, emitted, cursorRegressed, noticeViolation,
                               disconnectCount>>

\* CLI ap read step 2: stdout flush succeeds (src/cli/output.rs:368-370)
ReadFlush(entry) ==
    /\ entry \in pendingReads
    /\ ~entry.flushed
    /\ LET flushedEntry == [entry EXCEPT !.flushed = TRUE]
       IN /\ pendingReads' = (pendingReads \ {entry}) \cup {flushedEntry}
          /\ emitted' = [emitted EXCEPT ![Subject] = @ \cup entry.items]
          /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                         attState, graceDue, streamCount, pollActive,
                         pageTokens, cursorRegressed, noticeViolation, disconnectCount>>

\* CLI ap read step 3: ap.accept(token) after flush (src/cli.rs:42-55, src/store.rs:252-269)
ReadAccept(entry) ==
    /\ entry \in pendingReads
    /\ entry.flushed
    /\ LET cur == cursor[Subject]
       IN IF AcceptAllowed(cur, entry.lower, entry.upper)
          THEN LET next == PosMax(cur, entry.upper)
                   changed == next # cur
               IN /\ (changed => rev < MaxRev)
                  /\ rev' = IF changed THEN rev + 1 ELSE rev
                  /\ cursor' = [cursor EXCEPT ![Subject] = next]
                  /\ cursorRegressed' = (cursorRegressed \/ ~PosLeq(cur, next))
                  /\ pendingReads' = pendingReads \ {entry}
                  /\ UNCHANGED <<posts, activeJoin, pastMembers, watches, attState, graceDue,
                                 streamCount, pollActive, pageTokens, emitted,
                                 noticeViolation, disconnectCount>>
          ELSE /\ pendingReads' = pendingReads \ {entry}
               /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                              attState, graceDue, streamCount, pollActive,
                              pageTokens, emitted, cursorRegressed, noticeViolation,
                              disconnectCount>>

\* CLI ap read crashes before flush OR after flush before ap.accept succeeds
ReadAbort(entry) ==
    /\ entry \in pendingReads
    /\ pendingReads' = pendingReads \ {entry}
    /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                   attState, graceDue, streamCount, pollActive,
                   pageTokens, emitted, cursorRegressed, noticeViolation, disconnectCount>>

\* Native RPC ap.peek with cursor (page 2+): src/daemon/native.rs:186-206, src/store/query.rs:49-75
PeekWithCursor(baseUpper, lim) ==
    /\ Cardinality(pageTokens) < 1
    /\ LET lower == PosMax(baseUpper, cursor[Subject])
           avail == AttentionIndicesAfter(Subject, lower)
       IN /\ avail # {}
          /\ LET chosen == MinKIndices(avail, lim)
                 upper == posts[MaxIndex(chosen)].pos
                 itemPos == { posts[i].pos : i \in chosen }
                 tok == [lower |-> lower, upper |-> upper, items |-> itemPos]
             IN /\ tok \notin pageTokens
                /\ pageTokens' = pageTokens \cup {tok}
                /\ emitted' = [emitted EXCEPT ![Subject] = @ \cup itemPos]
                /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                               attState, graceDue, streamCount, pollActive,
                               pendingReads, cursorRegressed, noticeViolation, disconnectCount>>

\* Native RPC caller attempts ap.accept on a cursor-peeked token (e.g. out-of-order page 2)
AcceptPageToken(tok) ==
    /\ tok \in pageTokens
    /\ LET cur == cursor[Subject]
       IN IF AcceptAllowed(cur, tok.lower, tok.upper)
          THEN LET next == PosMax(cur, tok.upper)
                   changed == next # cur
               IN /\ (changed => rev < MaxRev)
                  /\ rev' = IF changed THEN rev + 1 ELSE rev
                  /\ cursor' = [cursor EXCEPT ![Subject] = next]
                  /\ cursorRegressed' = (cursorRegressed \/ ~PosLeq(cur, next))
                  /\ pageTokens' = pageTokens \ {tok}
                  /\ UNCHANGED <<posts, activeJoin, pastMembers, watches, attState, graceDue,
                                 streamCount, pollActive, pendingReads, emitted,
                                 noticeViolation, disconnectCount>>
          ELSE /\ pageTokens' = pageTokens \ {tok}
               /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches,
                              attState, graceDue, streamCount, pollActive,
                              pendingReads, emitted, cursorRegressed, noticeViolation,
                              disconnectCount>>

-----------------------------------------------------------------------------
(* Presence & departure grace lifecycle for Subject: src/daemon.rs:52-112, src/store.rs:271-327 *)

AttachStream ==
    /\ streamCount < MaxStreams
    /\ LET wasOnline == SubjectOnline
           needsStoreWrite == ~wasOnline /\ attState # "connected"
       IN /\ (needsStoreWrite => rev < MaxRev)
          /\ rev' = IF needsStoreWrite THEN rev + 1 ELSE rev
          /\ attState' = IF ~wasOnline THEN "connected" ELSE attState
          /\ graceDue' = IF ~wasOnline THEN FALSE ELSE graceDue
          /\ disconnectCount' = IF ~wasOnline THEN 0 ELSE disconnectCount
          /\ streamCount' = streamCount + 1
          /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, watches, pollActive,
                         pendingReads, pageTokens, emitted, cursorRegressed, noticeViolation>>

EndStream ==
    /\ streamCount > 0
    /\ LET nextCount == streamCount - 1
           nowOffline == nextCount = 0 /\ ~pollActive
           needsDetach == nowOffline /\ attState = "connected"
       IN /\ (needsDetach => rev < MaxRev)
          /\ rev' = IF needsDetach THEN rev + 1 ELSE rev
          /\ attState' = IF needsDetach THEN "detached" ELSE attState
          /\ graceDue' = IF needsDetach THEN FALSE ELSE graceDue
          /\ streamCount' = nextCount
          /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, watches, pollActive,
                         pendingReads, pageTokens, emitted, cursorRegressed, noticeViolation,
                         disconnectCount>>

AttachPoll ==
    /\ ~pollActive
    /\ LET wasOnline == SubjectOnline
           needsStoreWrite == ~wasOnline /\ attState # "connected"
       IN /\ (needsStoreWrite => rev < MaxRev)
          /\ rev' = IF needsStoreWrite THEN rev + 1 ELSE rev
          /\ attState' = IF ~wasOnline THEN "connected" ELSE attState
          /\ graceDue' = IF ~wasOnline THEN FALSE ELSE graceDue
          /\ disconnectCount' = IF ~wasOnline THEN 0 ELSE disconnectCount
          /\ pollActive' = TRUE
          /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, watches, streamCount,
                         pendingReads, pageTokens, emitted, cursorRegressed, noticeViolation>>

ExpirePoll ==
    /\ pollActive
    /\ LET nowOffline == streamCount = 0
           needsDetach == nowOffline /\ attState = "connected"
       IN /\ (needsDetach => rev < MaxRev)
          /\ rev' = IF needsDetach THEN rev + 1 ELSE rev
          /\ attState' = IF needsDetach THEN "detached" ELSE attState
          /\ graceDue' = IF needsDetach THEN FALSE ELSE graceDue
          /\ pollActive' = FALSE
          /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, watches, streamCount,
                         pendingReads, pageTokens, emitted, cursorRegressed, noticeViolation,
                         disconnectCount>>

GraceElapsed ==
    /\ attState = "detached"
    /\ ~graceDue
    /\ graceDue' = TRUE
    /\ UNCHANGED <<rev, posts, activeJoin, pastMembers, cursor, watches, attState,
                   streamCount, pollActive, pendingReads, pageTokens, emitted,
                   cursorRegressed, noticeViolation, disconnectCount>>

\* Store::depart_due (src/store.rs:309-327)
DepartDue ==
    /\ attState = "detached"
    /\ graceDue
    /\ rev < MaxRev
    /\ LET activeRooms == { r \in Rooms : activeJoin[r][Subject] > 0 }
           roomList == IF "r1" \in activeRooms /\ "r2" \in activeRooms THEN <<"r1", "r2">>
                       ELSE IF "r1" \in activeRooms THEN <<"r1">>
                       ELSE IF "r2" \in activeRooms THEN <<"r2">>
                       ELSE << >>
           newRev == rev + 1
           noticeFor(idx) ==
               LET rm == roomList[idx]
                   actual == NoticeRecipientsSQL(Subject, rm, newRev, activeJoin, pastMembers)
               IN [room |-> rm, pos |-> Pos(newRev, idx), author |-> "system",
                   mentions |-> actual, isNotice |-> TRUE]
           anyBad == \E idx \in 1..Len(roomList) :
               LET rm == roomList[idx]
                   actual == NoticeRecipientsSQL(Subject, rm, newRev, activeJoin, pastMembers)
                   expected == ExpectedNoticeRecipients(Subject, rm)
               IN actual # expected \/ Subject \in actual
           newPosts == [idx \in 1..Len(roomList) |-> noticeFor(idx)]
       IN /\ Len(posts) + Len(roomList) <= MaxPosts
          /\ rev' = newRev
          /\ posts' = posts \o newPosts
          /\ noticeViolation' = (noticeViolation \/ anyBad)
          /\ attState' = "departed"
          /\ graceDue' = FALSE
          /\ disconnectCount' = disconnectCount + 1
          /\ UNCHANGED <<activeJoin, pastMembers, cursor, watches, streamCount,
                         pollActive, pendingReads, pageTokens, emitted, cursorRegressed>>

\* Daemon restart: Hub::open calls Store::boot (src/daemon.rs:162, src/store.rs:287-299)
DaemonBoot ==
    /\ SubjectOnline
    /\ rev < MaxRev
    /\ rev' = IF attState = "connected" THEN rev + 1 ELSE rev
    /\ attState' = IF attState = "connected" THEN "detached" ELSE attState
    /\ graceDue' = IF attState = "connected" THEN FALSE ELSE graceDue
    /\ streamCount' = 0
    /\ pollActive' = FALSE
    /\ UNCHANGED <<posts, activeJoin, pastMembers, cursor, watches,
                   pendingReads, pageTokens, emitted, cursorRegressed,
                   noticeViolation, disconnectCount>>

BoundReached ==
    /\ (rev >= MaxRev \/ Len(posts) >= MaxPosts)
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
(* Next-state relation *)

(* Action wrappers so TLC and /statechart name every transition cleanly *)

ReadFlushAny == \E e \in pendingReads : ReadFlush(e)
ReadAcceptAny == \E e \in pendingReads : ReadAccept(e)
ReadAbortAny == \E e \in pendingReads : ReadAbort(e)
PeekWithCursorAny ==
    \E base \in ({ e.upper : e \in pendingReads } \cup { t.upper : t \in pageTokens }) :
        PeekWithCursor(base, 1)
AcceptPageTokenAny == \E tok \in pageTokens : AcceptPageToken(tok)

Next ==
    \/ \E s \in Sessions, r \in Rooms : Join(s, r)
    \/ \E s \in Sessions, r \in Rooms : Leave(s, r)
    \/ \E w \in Sessions \ {Subject}, off \in BOOLEAN : WatchToggle(w, Subject, off)
    \/ \E a \in Sessions, r \in Rooms : Post(a, r, {Subject})
    \/ \E lim \in {1, 2} : ReadPeek(lim)
    \/ ReadFlushAny
    \/ ReadAcceptAny
    \/ ReadAbortAny
    \/ PeekWithCursorAny
    \/ AcceptPageTokenAny
    \/ AttachStream
    \/ EndStream
    \/ AttachPoll
    \/ ExpirePoll
    \/ GraceElapsed
    \/ DepartDue
    \/ DaemonBoot
    \/ BoundReached

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Invariants *)

\* 1. Attention cursor never regresses.
CursorMonotonic == ~cursorRegressed

\* 2. No eligible post in a session's current room membership can be skipped
\*    by advancing cursor[s] unless it was actually emitted/delivered to s.
NoEligiblePostSkipped ==
    \A s \in Sessions :
        \A i \in 1..Len(posts) :
            (Eligible(s, posts[i]) /\ PosLeq(posts[i].pos, cursor[s]))
                => posts[i].pos \in emitted[s]

\* 3. Pre-leave / pre-rejoin posts never leak into current attention.
NoPreRejoinLeak ==
    \A s \in Sessions :
        \A i \in 1..Len(posts) :
            (i \in AttentionIndicesAfter(s, cursor[s])) =>
                /\ activeJoin[posts[i].room][s] > 0
                /\ activeJoin[posts[i].room][s] <= posts[i].pos.rev

\* 4. Every departure notice (leave or disconnect) mentions the exact semantic
\*    set of current-room watchers and unfetched-post authors, never mentions
\*    the subject itself, and fires at most once per disconnect episode.
NoticeSoundnessAndCompleteness ==
    /\ ~noticeViolation
    /\ disconnectCount <= 1

\* 5. Daemon Presence and SQLite attachment table never disagree on online status.
PresenceAttachmentConsistency ==
    /\ (SubjectOnline => attState = "connected")
    /\ (~SubjectOnline => attState # "connected")

\* 6. Author delivery status in Store::get matches attention eligibility and cursor.
DeliveryStateMatchesAttention ==
    \A i \in 1..Len(posts) :
        ~posts[i].isNotice =>
            \A s \in posts[i].mentions :
                /\ (DeliveryState(posts[i], s) = "unfetched")
                    <=> (Eligible(s, posts[i]) /\ PosLt(cursor[s], posts[i].pos))
                /\ (DeliveryState(posts[i], s) = "fetched")
                    => (posts[i].pos \in emitted[s])
                /\ (DeliveryState(posts[i], s) = "left")
                    <=> ~Eligible(s, posts[i])

=============================================================================
