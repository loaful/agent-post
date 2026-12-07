use super::*;

const ATTENTION: &str = "FROM mention n JOIN post p ON p.id=n.post
    JOIN member m ON m.room=p.room AND m.session=n.session AND m.left_rev IS NULL AND m.joined_rev<=p.rev";
const AFTER: &str = "WHERE n.session=?1 AND (p.rev,p.ordinal)>(?2,?3)";
const POST_FIELDS: &str =
    "p.id,p.room,p.seq,p.rev,p.ordinal,coalesce(s.address,'system'),p.body,p.reply_to,p.at";
const AUTHOR: &str = "LEFT JOIN session s ON s.id=p.author";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotKey {
    Session(String),
    Room(String),
    Member { room: String, address: String },
    Watch { watcher: String, target: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotCursor {
    pub watermark: Position,
    pub last: SnapshotKey,
}

#[derive(Debug)]
pub struct SnapshotPage {
    pub watermark: Position,
    pub sessions: Vec<Value>,
    pub rooms: Vec<Value>,
    pub members: Vec<Value>,
    pub watches: Vec<Value>,
    pub next: Option<SnapshotCursor>,
}

#[cfg(test)]
#[derive(Debug)]
pub struct IssuedPage {
    owner: Principal,
    store_id: String,
    pub(super) lower: Position,
    pub(super) upper: Position,
}

#[cfg(test)]
impl IssuedPage {
    pub(super) fn belongs_to(&self, principal: &Principal, store_id: &str) -> bool {
        &self.owner == principal && self.store_id == store_id
    }
}

impl Store {
    pub fn unread(&self, principal: &Principal) -> Result<i64> {
        let id = principal.as_str();
        let lower = cursor(&self.db, id)?;
        Ok(self.db.query_row(
            &format!("SELECT count(*) {ATTENTION} {AFTER}"),
            params![id, lower.rev, lower.ordinal],
            |row| row.get(0),
        )?)
    }

    #[cfg(test)]
    pub fn peek(&self, principal: &Principal, limit: i64) -> Result<(Peek, IssuedPage)> {
        let peek = self.peek_after(principal, limit, None)?;
        let issued = IssuedPage {
            owner: principal.clone(),
            store_id: self.id()?,
            lower: peek.lower,
            upper: peek.upper,
        };
        Ok((peek, issued))
    }

    pub fn peek_after(
        &self,
        principal: &Principal,
        limit: i64,
        after: Option<Position>,
    ) -> Result<Peek> {
        let id = principal.as_str();
        let current = cursor(&self.db, id)?;
        let lower = after.map_or(current, |position| position.max(current));
        let total = self.db.query_row(
            &format!("SELECT count(*) {ATTENTION} {AFTER}"),
            params![id, lower.rev, lower.ordinal],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {POST_FIELDS} {ATTENTION} {AUTHOR} {AFTER} ORDER BY p.rev,p.ordinal LIMIT ?4"
        );
        let items = posts(&self.db, &sql, params![id, lower.rev, lower.ordinal, limit])?;
        let upper = items.last().map_or(lower, |post| post.position);
        let page = Page {
            truncated: (items.len() as i64) < total,
            items,
            total,
            next_cursor: None,
        };
        Ok(Peek { lower, upper, page })
    }

    pub fn history(
        &self,
        principal: Option<&Principal>,
        room: &str,
        after: i64,
        limit: i64,
    ) -> Result<Page<Post>> {
        if let Some(principal) = principal {
            require_member(&self.db, principal.as_str(), room)?;
        }
        let sql = format!(
            "SELECT {POST_FIELDS} FROM post p {AUTHOR} WHERE p.room=?1 AND p.seq>?2 ORDER BY p.seq LIMIT ?3"
        );
        let items = posts(&self.db, &sql, params![room, after, limit])?;
        let total = self.db.query_row(
            "SELECT count(*) FROM post WHERE room=?1 AND seq>?2",
            params![room, after],
            |row| row.get(0),
        )?;
        let truncated = (items.len() as i64) < total;
        let next_cursor = items.last().filter(|_| truncated).map(|post| post.seq);
        Ok(Page {
            items,
            total,
            truncated,
            next_cursor,
        })
    }

    pub fn get(&self, principal: Option<&Principal>, id: &str) -> Result<Value> {
        let sql = format!(
            "SELECT {POST_FIELDS} FROM post p {AUTHOR} WHERE p.id=?1 AND (?2 IS NULL OR EXISTS (SELECT 1 FROM member m WHERE m.room=p.room AND m.session=?2 AND m.left_rev IS NULL))"
        );
        let caller = principal.map(Principal::as_str);
        let post = posts(&self.db, &sql, params![id, caller])?
            .pop()
            .ok_or_else(|| Fault::new(Kind::NotFound, "The post was not found in your rooms."))?;
        let mut data = serde_json::to_value(&post)?;
        if let Some(caller) = caller
            && address_of(&self.db, caller)? == post.author
        {
            let mut query = self.db.prepare_cached("SELECT n.session,s.address,m.joined_rev FROM mention n JOIN session s ON s.id=n.session LEFT JOIN member m ON m.session=n.session AND m.room=?2 AND m.left_rev IS NULL WHERE n.post=?1 ORDER BY s.address")?;
            let targets = query.query_map(params![id, post.room], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })?;
            let mut states = Vec::new();
            for target in targets {
                let (session, address, joined_rev) = target?;
                let position = cursor(&self.db, &session)?;
                let state = if joined_rev.is_none_or(|rev| rev > post.position.rev) {
                    "left"
                } else if post.position <= position {
                    "fetched"
                } else {
                    "unfetched"
                };
                states.push(json!({"address":address,"state":state,"reachability":reachability(&self.db,&session)?}));
            }
            data["targets"] = json!(states);
        }
        Ok(data)
    }

    pub fn who(
        &self,
        principal: Option<&Principal>,
        room: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Page<Value>> {
        let caller = principal.map(Principal::as_str);
        if let (Some(caller), Some(room)) = (caller, room) {
            require_member(&self.db, caller, room)?;
        }
        let conditions = "WHERE (?2 IS NULL OR EXISTS(SELECT 1 FROM member m WHERE m.room=?2 AND m.session=s.id AND m.left_rev IS NULL))
            AND (?1 IS NULL OR ?2 IS NOT NULL OR s.id=?1 OR EXISTS(SELECT 1 FROM member a JOIN member b ON b.room=a.room WHERE a.session=?1 AND b.session=s.id AND a.left_rev IS NULL AND b.left_rev IS NULL))";
        let total = self.db.query_row(
            &format!("SELECT count(*) FROM session s {conditions}"),
            params![caller, room],
            |row| row.get(0),
        )?;
        let mut query = self.db.prepare_cached(&format!("SELECT id,address FROM session s {conditions} ORDER BY s.id IS ?1 DESC,address LIMIT ?3 OFFSET ?4"))?;
        let ids = query.query_map(params![caller, room, limit, offset], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut items = Vec::new();
        for id in ids {
            let (id, address) = id?;
            items.push(json!({"address":address,"caller":caller==Some(id.as_str()),"reachability":reachability(&self.db,&id)?}));
        }
        let next = offset.saturating_add(items.len() as i64);
        let truncated = next < total;
        Ok(Page {
            items,
            total,
            truncated,
            next_cursor: truncated.then_some(next),
        })
    }

    pub fn status(&self, principal: Option<&Principal>) -> Result<Value> {
        let (sessions,rooms,posts) = self.db.query_row("SELECT (SELECT count(*) FROM session),(SELECT count(*) FROM room),(SELECT count(*) FROM post)",[],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)))?;
        let unread = principal.map(|p| self.unread(p)).transpose()?;
        let address: Option<String> = if let Some(p) = principal {
            self.db
                .query_row(
                    "SELECT address FROM session WHERE id=?1",
                    [p.as_str()],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            None
        };
        Ok(
            json!({"watermark":self.head()?,"sessions":sessions,"rooms":rooms,"posts":posts,"daemon":"running","store":"sqlite","address":address,"unread":unread}),
        )
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Result<Value> {
        let page = self.snapshot_page(None, None)?;
        Ok(json!({
            "watermark": page.watermark,
            "sessions": page.sessions,
            "rooms": page.rooms,
            "members": page.members,
            "watches": page.watches,
        }))
    }

    pub fn snapshot_page(
        &self,
        after: Option<&SnapshotCursor>,
        limit: Option<usize>,
    ) -> Result<SnapshotPage> {
        if limit == Some(0) {
            return Err(Fault::usage("Set limit from 1 to 256."));
        }
        let tx = self.db.unchecked_transaction()?;
        let watermark = head_in(&tx)?;
        if let Some(cursor) = after
            && cursor.watermark != watermark
        {
            return Err(Fault::new(
                Kind::Conflict,
                "The store changed while reading the snapshot. Restart ap.snapshot from the beginning.",
            ));
        }
        let after_key = after.map(|cursor| &cursor.last);
        let mut remaining = limit;
        let mut truncated = false;
        let mut last = None;

        let sessions = match after_key {
            None => take_section(
                snapshot_sessions(&tx, None, fetch_limit(remaining))?,
                &mut remaining,
                &mut truncated,
                &mut last,
                SnapshotKey::Session,
            ),
            Some(SnapshotKey::Session(address)) => take_section(
                snapshot_sessions(&tx, Some(address), fetch_limit(remaining))?,
                &mut remaining,
                &mut truncated,
                &mut last,
                SnapshotKey::Session,
            ),
            _ => Vec::new(),
        };

        let rooms = if truncated {
            Vec::new()
        } else {
            match after_key {
                None | Some(SnapshotKey::Session(_)) => take_section(
                    snapshot_rooms(&tx, None, fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    SnapshotKey::Room,
                ),
                Some(SnapshotKey::Room(id)) => take_section(
                    snapshot_rooms(&tx, Some(id), fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    SnapshotKey::Room,
                ),
                _ => Vec::new(),
            }
        };

        let members = if truncated {
            Vec::new()
        } else {
            match after_key {
                None | Some(SnapshotKey::Session(_)) | Some(SnapshotKey::Room(_)) => take_section(
                    snapshot_members(&tx, None, fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    |(room, address)| SnapshotKey::Member { room, address },
                ),
                Some(SnapshotKey::Member { room, address }) => take_section(
                    snapshot_members(&tx, Some((room, address)), fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    |(room, address)| SnapshotKey::Member { room, address },
                ),
                _ => Vec::new(),
            }
        };

        let watches = if truncated {
            Vec::new()
        } else {
            match after_key {
                Some(SnapshotKey::Watch { watcher, target }) => take_section(
                    snapshot_watches(&tx, Some((watcher, target)), fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    |(watcher, target)| SnapshotKey::Watch { watcher, target },
                ),
                _ => take_section(
                    snapshot_watches(&tx, None, fetch_limit(remaining))?,
                    &mut remaining,
                    &mut truncated,
                    &mut last,
                    |(watcher, target)| SnapshotKey::Watch { watcher, target },
                ),
            }
        };

        tx.commit()?;
        let next = if truncated {
            last.map(|last| SnapshotCursor { watermark, last })
        } else {
            None
        };
        Ok(SnapshotPage {
            watermark,
            sessions,
            rooms,
            members,
            watches,
            next,
        })
    }

    pub fn head(&self) -> Result<Position> {
        head_in(&self.db)
    }

    pub fn floor(&self) -> Result<Position> {
        Ok(self.db.query_row(
            "SELECT floor_rev,floor_ordinal FROM state",
            [],
            position_row,
        )?)
    }

    pub fn facts(&self, after: Position, limit: i64) -> Result<Vec<Change>> {
        let mut query = self.db.prepare_cached("SELECT rev,ordinal,at,kind,room,ref FROM change WHERE (rev,ordinal)>(?1,?2) ORDER BY rev,ordinal LIMIT ?3")?;
        Ok(query
            .query_map(params![after.rev, after.ordinal, limit], |row| {
                Ok(Change {
                    position: position_row(row)?,
                    at: row.get(2)?,
                    kind: row.get(3)?,
                    room: row.get(4)?,
                    reference: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn wakes(
        &self,
        principal: &Principal,
        after: Position,
        limit: i64,
    ) -> Result<Vec<(Position, Millis)>> {
        let mut query = self.db.prepare_cached(&format!(
            "SELECT p.rev,p.ordinal,p.at {ATTENTION} {AFTER} ORDER BY p.rev,p.ordinal LIMIT ?4"
        ))?;
        Ok(query
            .query_map(
                params![principal.as_str(), after.rev, after.ordinal, limit],
                |row| Ok((position_row(row)?, row.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?)
    }
}

fn head_in(db: &Connection) -> Result<Position> {
    Ok(db
        .query_row(
            "SELECT rev,ordinal FROM change ORDER BY rev DESC,ordinal DESC LIMIT 1",
            [],
            position_row,
        )
        .optional()?
        .unwrap_or_default())
}

fn fetch_limit(remaining: Option<usize>) -> i64 {
    remaining.map_or(-1, |budget| (budget as i64).saturating_add(1))
}

fn take_section<K>(
    mut rows: Vec<(K, Value)>,
    remaining: &mut Option<usize>,
    truncated: &mut bool,
    last: &mut Option<SnapshotKey>,
    into_key: impl FnOnce(K) -> SnapshotKey,
) -> Vec<Value> {
    if let Some(budget) = remaining.as_mut() {
        if rows.len() > *budget {
            *truncated = true;
            rows.truncate(*budget);
        }
        *budget -= rows.len();
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut tail = None;
    for (key, value) in rows {
        tail = Some(key);
        items.push(value);
    }
    if let Some(key) = tail {
        *last = Some(into_key(key));
    }
    items
}

fn snapshot_sessions(
    db: &Connection,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<(String, Value)>> {
    let sql = if after.is_some() {
        "SELECT s.address, a.session IS NOT NULL, a.detached_at
         FROM session s
         LEFT JOIN attachment a ON a.session = s.id
         WHERE s.address > ?1
         ORDER BY s.address
         LIMIT ?2"
    } else {
        "SELECT s.address, a.session IS NOT NULL, a.detached_at
         FROM session s
         LEFT JOIN attachment a ON a.session = s.id
         ORDER BY s.address
         LIMIT ?1"
    };
    let mut query = db.prepare_cached(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        let address: String = row.get(0)?;
        let attached: bool = row.get(1)?;
        let detached_at: Option<Millis> = row.get(2)?;
        let reach = match (attached, detached_at) {
            (false, _) => Reachability::Unknown,
            (true, None) => Reachability::Connected,
            (true, Some(since)) => Reachability::Disconnected { since },
        };
        let value = json!({"address": address, "caller": false, "reachability": reach});
        Ok((address, value))
    };
    let rows = if let Some(after) = after {
        query.query_map(params![after, limit], map_row)?
    } else {
        query.query_map(params![limit], map_row)?
    };
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn snapshot_rooms(
    db: &Connection,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<(String, Value)>> {
    let sql = if after.is_some() {
        "SELECT id, kind FROM room WHERE id > ?1 ORDER BY id LIMIT ?2"
    } else {
        "SELECT id, kind FROM room ORDER BY id LIMIT ?1"
    };
    let mut query = db.prepare_cached(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let value = json!({"id": id, "kind": kind});
        Ok((id, value))
    };
    let rows = if let Some(after) = after {
        query.query_map(params![after, limit], map_row)?
    } else {
        query.query_map(params![limit], map_row)?
    };
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn snapshot_members(
    db: &Connection,
    after: Option<(&str, &str)>,
    limit: i64,
) -> Result<Vec<((String, String), Value)>> {
    let sql = if after.is_some() {
        "SELECT m.room, s.address, m.joined_rev
         FROM member m
         JOIN session s ON s.id = m.session
         WHERE m.left_rev IS NULL AND (m.room, s.address) > (?1, ?2)
         ORDER BY m.room, s.address
         LIMIT ?3"
    } else {
        "SELECT m.room, s.address, m.joined_rev
         FROM member m
         JOIN session s ON s.id = m.session
         WHERE m.left_rev IS NULL
         ORDER BY m.room, s.address
         LIMIT ?1"
    };
    let mut query = db.prepare_cached(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        let room: String = row.get(0)?;
        let address: String = row.get(1)?;
        let joined_rev: i64 = row.get(2)?;
        let value = json!({"room": room, "address": address, "joined_rev": joined_rev});
        Ok(((room, address), value))
    };
    let rows = if let Some((room, address)) = after {
        query.query_map(params![room, address, limit], map_row)?
    } else {
        query.query_map(params![limit], map_row)?
    };
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn snapshot_watches(
    db: &Connection,
    after: Option<(&str, &str)>,
    limit: i64,
) -> Result<Vec<((String, String), Value)>> {
    let sql = if after.is_some() {
        "SELECT a.address, b.address
         FROM watch w
         JOIN session a ON a.id = w.watcher
         JOIN session b ON b.id = w.target
         WHERE (a.address, b.address) > (?1, ?2)
         ORDER BY a.address, b.address
         LIMIT ?3"
    } else {
        "SELECT a.address, b.address
         FROM watch w
         JOIN session a ON a.id = w.watcher
         JOIN session b ON b.id = w.target
         ORDER BY a.address, b.address
         LIMIT ?1"
    };
    let mut query = db.prepare_cached(sql)?;
    let map_row = |row: &rusqlite::Row<'_>| {
        let watcher: String = row.get(0)?;
        let target: String = row.get(1)?;
        let value = json!({"watcher": watcher, "target": target});
        Ok(((watcher, target), value))
    };
    let rows = if let Some((watcher, target)) = after {
        query.query_map(params![watcher, target, limit], map_row)?
    } else {
        query.query_map(params![limit], map_row)?
    };
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn posts(db: &Connection, sql: &str, values: impl rusqlite::Params) -> Result<Vec<Post>> {
    let mut query = db.prepare_cached(sql)?;
    let items = query.query_map(values, |row| {
        Ok(Post {
            id: row.get(0)?,
            room: row.get(1)?,
            seq: row.get(2)?,
            position: Position {
                rev: row.get(3)?,
                ordinal: row.get(4)?,
            },
            author: row.get(5)?,
            body: row.get(6)?,
            mentions: Vec::new(),
            reply_to: row.get(7)?,
            at: row.get(8)?,
        })
    })?;
    let mut posts = Vec::new();
    for item in items {
        let mut post = item?;
        post.mentions = strings(
            db,
            "SELECT s.address FROM mention n JOIN session s ON s.id=n.session WHERE n.post=?1 ORDER BY s.address",
            [&post.id],
        )?;
        posts.push(post);
    }
    Ok(posts)
}
