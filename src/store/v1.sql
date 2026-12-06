CREATE TABLE IF NOT EXISTS state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    id TEXT NOT NULL,
    rev INTEGER NOT NULL DEFAULT 0,
    floor_rev INTEGER NOT NULL DEFAULT 0,
    floor_ordinal INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS session (id TEXT PRIMARY KEY, address TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS room (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('team','dm')));
CREATE TABLE IF NOT EXISTS member (
    room TEXT REFERENCES room(id),
    session TEXT REFERENCES session(id),
    joined_rev INTEGER NOT NULL,
    left_rev INTEGER,
    PRIMARY KEY (room, session, joined_rev)
);
CREATE UNIQUE INDEX IF NOT EXISTS current_member ON member(room, session) WHERE left_rev IS NULL;
CREATE INDEX IF NOT EXISTS member_sessions ON member(session, room) WHERE left_rev IS NULL;
CREATE TABLE IF NOT EXISTS post (
    id TEXT PRIMARY KEY,
    room TEXT NOT NULL REFERENCES room(id),
    seq INTEGER NOT NULL,
    rev INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    reply_to TEXT REFERENCES post(id),
    intent TEXT,
    at INTEGER NOT NULL,
    result TEXT,

    UNIQUE(room, seq),
    UNIQUE(rev, ordinal)
);
CREATE TABLE IF NOT EXISTS mention (
    post TEXT REFERENCES post(id), session TEXT REFERENCES session(id),
    PRIMARY KEY (post, session)
);
CREATE INDEX IF NOT EXISTS mentions_by_recipient ON mention(session, post);
CREATE TABLE IF NOT EXISTS cursor (
    session TEXT PRIMARY KEY REFERENCES session(id), rev INTEGER NOT NULL, ordinal INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS watch (
    watcher TEXT REFERENCES session(id), target TEXT REFERENCES session(id), PRIMARY KEY (watcher, target)
);
CREATE INDEX IF NOT EXISTS watch_targets ON watch(target, watcher);
CREATE TABLE IF NOT EXISTS attachment (
    session TEXT PRIMARY KEY REFERENCES session(id),
    detached_at INTEGER,
    notice_sent INTEGER NOT NULL DEFAULT 0 CHECK(notice_sent IN (0,1))
);
CREATE TABLE IF NOT EXISTS change (
    rev INTEGER, ordinal INTEGER, kind TEXT NOT NULL, room TEXT REFERENCES room(id), ref TEXT NOT NULL, at INTEGER NOT NULL,
    PRIMARY KEY (rev, ordinal)
) WITHOUT ROWID;
