mod query;

#[cfg(test)]
pub use query::IssuedPage;
pub use query::{SnapshotCursor, SnapshotKey};

use crate::kernel::{self, Fault, Kind, Millis, Position, Principal, Reachability, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path};
use uuid::Uuid;

const RETENTION: i64 = 4096;

impl From<rusqlite::Error> for Fault {
    fn from(_: rusqlite::Error) -> Self {
        Self::new(Kind::Runtime, "The SQLite operation failed.")
    }
}

impl From<serde_json::Error> for Fault {
    fn from(_: serde_json::Error) -> Self {
        Self::new(
            Kind::Runtime,
            "Stored data could not be encoded or decoded.",
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostInput {
    pub id: Uuid,
    pub target: String,
    pub body: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reply_to: Option<Uuid>,
    #[serde(default)]
    pub watch: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub room: String,
    pub seq: i64,
    #[serde(flatten)]
    pub position: Position,
    pub author: String,
    pub body: String,
    pub mentions: Vec<String>,
    pub reply_to: Option<String>,
    pub at: Millis,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: i64,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Peek {
    pub lower: Position,
    pub upper: Position,
    #[serde(flatten)]
    pub page: Page<Post>,
}

#[derive(Debug, Serialize)]
pub struct Change {
    #[serde(flatten)]
    pub position: Position,
    pub at: Millis,
    pub kind: String,
    pub room: Option<String>,
    #[serde(rename = "ref")]
    pub reference: String,
}

pub struct Store {
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        if cfg!(target_os = "macos") {
            db.pragma_update(None, "fullfsync", true)?;
            db.pragma_update(None, "checkpoint_fullfsync", true)?;
        }
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 1 {
            return Err(Fault::new(
                Kind::Conflict,
                "The database requires a newer ap binary.",
            ));
        }
        if version == 0 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(include_str!("store/v1.sql"))?;
            tx.execute(
                "INSERT INTO state(singleton,id) VALUES (1,?1)",
                [Uuid::new_v4().to_string()],
            )?;
            tx.pragma_update(None, "user_version", 1)?;
            tx.commit()?;
        }
        Ok(Self { db })
    }

    pub fn id(&self) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT id FROM state", [], |row| row.get(0))?)
    }

    fn write<T>(
        &mut self,
        now: Millis,
        preview: bool,
        operation: impl FnOnce(&mut Mutation<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut write = Mutation {
            tx: self.db.transaction()?,
            now,
            position: None,
        };
        let result = operation(&mut write)?;
        if preview {
            write.tx.rollback()?;
        } else {
            write.prune()?;
            write.tx.commit()?;
        }
        Ok(result)
    }

    pub fn join(
        &mut self,
        principal: &Principal,
        name: &str,
        now: Millis,
        preview: bool,
    ) -> Result<Value> {
        kernel::room(name)?;
        self.write(now, preview, |write| {
            let address = write.ensure_session(principal)?;
            let changed = !member(&write.tx, principal.as_str(), name)?;
            if changed {
                write
                    .tx
                    .execute("INSERT OR IGNORE INTO room VALUES (?1,'team')", [name])?;
                let position = write.change("join", Some(name), &address)?;
                write.tx.execute(
                    "INSERT INTO member VALUES (?1,?2,?3,NULL)",
                    params![name, principal.as_str(), position.rev],
                )?;
            }
            Ok(json!({"room":name,"address":address,"changed":changed}))
        })
    }

    pub fn leave(
        &mut self,
        principal: &Principal,
        name: &str,
        now: Millis,
        preview: bool,
    ) -> Result<Value> {
        kernel::room(name)?;
        let id = principal.as_str();
        self.write(now, preview, |write| {
            let changed = member(&write.tx, id, name)?;
            if changed {
                let address = address_of(&write.tx, id)?;
                let position = write.change("leave", Some(name), &address)?;
                write.tx.execute("UPDATE member SET left_rev=?3 WHERE room=?1 AND session=?2 AND left_rev IS NULL", params![name, id, position.rev])?;
                write.notice(id, name, &address, "left the room")?;
            }
            Ok(json!({"room":name,"changed":changed}))
        })
    }

    pub fn watch(
        &mut self,
        principal: &Principal,
        target: &str,
        off: bool,
        now: Millis,
        preview: bool,
    ) -> Result<Value> {
        let target = kernel::address(target)?;
        self.write(now, preview, |write| {
            let watcher = principal.as_str();
            let id = resolve(&write.tx, target)?;
            if watcher == id || (!off && !shared_room(&write.tx, watcher, &id, false)?) {
                return Err(denied("Watch an address in a room you share."));
            }
            let changed = write.set_watch(watcher, &id, target, off)?;
            Ok(json!({"changed":changed,"target":target,"reachability":reachability(&write.tx,&id)?}))
        })
    }

    pub fn post(
        &mut self,
        principal: &Principal,
        mut input: PostInput,
        now: Millis,
        preview: bool,
    ) -> Result<Value> {
        kernel::body(&input.body)?;
        let target = input.target.starts_with('@');
        if target {
            kernel::address(&input.target)?;
        } else {
            kernel::room(&input.target)?;
        }
        input.mentions = input
            .mentions
            .iter()
            .map(|address| kernel::address(address).map(str::to_owned))
            .collect::<Result<BTreeSet<_>>>()?
            .into_iter()
            .collect();
        self.write(now, preview, |write| write.post(principal, input))
    }

    #[cfg(test)]
    pub fn accept(
        &mut self,
        principal: &Principal,
        issued: &IssuedPage,
        now: Millis,
    ) -> Result<Value> {
        if !issued.belongs_to(principal, &self.id()?) {
            return Err(denied(
                "This attention page belongs to another session or store.",
            ));
        }
        self.accept_authenticated_page(principal, issued.lower, issued.upper, now)
    }

    pub(crate) fn accept_authenticated_page(
        &mut self,
        principal: &Principal,
        lower: Position,
        upper: Position,
        now: Millis,
    ) -> Result<Value> {
        self.write(now, false, |write| {
            let id = principal.as_str();
            let current = cursor(&write.tx, id)?;
            let next = kernel::accept_position(current, lower, upper)?;
            if next != current {
                write.tx.execute("INSERT INTO cursor VALUES (?1,?2,?3) ON CONFLICT(session) DO UPDATE SET rev=excluded.rev, ordinal=excluded.ordinal", params![id, next.rev, next.ordinal])?;
                write.change("accept", None, &address_of(&write.tx, id)?)?;
            }
            Ok(json!({"changed":next != current,"cursor":next}))
        })
    }

    pub fn attached(&mut self, principal: &Principal, now: Millis) -> Result<()> {
        self.write(now, false, |write| {
            let id = principal.as_str();
            let address = write.ensure_session(principal)?;
            if reachability(&write.tx, id)? != Reachability::Connected {
                write.tx.execute("INSERT INTO attachment VALUES (?1,NULL,0) ON CONFLICT(session) DO UPDATE SET detached_at=NULL, notice_sent=0", [id])?;
                write.change("attach", None, &address)?;
            }
            Ok(())
        })
    }

    pub fn detached(&mut self, principal: &Principal, at: Millis) -> Result<()> {
        self.write(at, false, |write| write.detach(principal.as_str()))
    }

    pub fn boot(&mut self, now: Millis) -> Result<()> {
        self.write(now, false, |write| {
            let attached = strings(
                &write.tx,
                "SELECT session FROM attachment WHERE detached_at IS NULL",
                [],
            )?;
            for id in attached {
                write.detach(&id)?;
            }
            Ok(())
        })
    }

    pub fn next_notice(&self) -> Result<Option<Millis>> {
        Ok(self.db.query_row(
            "SELECT min(detached_at) FROM attachment WHERE notice_sent=0",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn depart_due(&mut self, now: Millis, grace: Millis) -> Result<()> {
        if !self
            .next_notice()?
            .is_some_and(|since| kernel::notice_due(since, now, grace))
        {
            return Ok(());
        }
        self.write(now, false, |write| {
            let due = strings(&write.tx,"SELECT session FROM attachment WHERE notice_sent=0 AND detached_at<=?1 ORDER BY session", [now.saturating_sub(grace)])?;
            for id in due {
                let address = address_of(&write.tx, &id)?;
                let rooms = strings(&write.tx,"SELECT room FROM member WHERE session=?1 AND left_rev IS NULL ORDER BY room", [&id])?;
                for room in rooms { write.notice(&id, &room, &address, "disconnected")?; }
                write.tx.execute("UPDATE attachment SET notice_sent=1 WHERE session=?1", [&id])?;
                write.change("departure", None, &address)?;
            }
            Ok(())
        })
    }
}

struct Mutation<'a> {
    tx: Transaction<'a>,
    now: Millis,
    position: Option<Position>,
}

impl Mutation<'_> {
    fn change(&mut self, kind: &str, room: Option<&str>, reference: &str) -> Result<Position> {
        let position = match self.position {
            Some(previous) => Position {
                ordinal: previous.ordinal + 1,
                ..previous
            },
            None => Position {
                rev: self
                    .tx
                    .query_row("UPDATE state SET rev=rev+1 RETURNING rev", [], |row| {
                        row.get(0)
                    })?,
                ordinal: 1,
            },
        };
        self.tx.execute(
            "INSERT INTO change VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                position.rev,
                position.ordinal,
                kind,
                room,
                reference,
                self.now
            ],
        )?;
        self.position = Some(position);
        Ok(position)
    }

    fn prune(&self) -> Result<()> {
        if self.position.is_none() {
            return Ok(());
        }
        let cut = self
            .tx
            .query_row(
                "SELECT rev,ordinal FROM change ORDER BY rev DESC,ordinal DESC LIMIT 1 OFFSET ?1",
                [RETENTION],
                position_row,
            )
            .optional()?;
        if let Some(cut) = cut {
            self.tx.execute(
                "UPDATE state SET floor_rev=?1,floor_ordinal=?2",
                params![cut.rev, cut.ordinal],
            )?;
            self.tx.execute(
                "DELETE FROM change WHERE (rev,ordinal)<=(?1,?2)",
                params![cut.rev, cut.ordinal],
            )?;
        }
        Ok(())
    }

    fn ensure_session(&mut self, principal: &Principal) -> Result<String> {
        let id = principal.as_str();
        if let Some(address) = self
            .tx
            .query_row("SELECT address FROM session WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?
        {
            return Ok(address);
        }
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        for _ in 0..128 {
            let random = Uuid::new_v4();
            let suffix: String = random.as_bytes()[..4]
                .iter()
                .map(|&byte| ALPHABET[usize::from(byte) % ALPHABET.len()] as char)
                .collect();
            let address = format!("{}-{suffix}", principal.harness());
            if self.tx.execute(
                "INSERT INTO session VALUES (?1,?2) ON CONFLICT(address) DO NOTHING",
                params![id, address],
            )? == 1
            {
                self.change("session", None, &address)?;
                return Ok(address);
            }
        }
        Err(Fault::new(
            Kind::Runtime,
            "A unique session address could not be allocated.",
        ))
    }

    fn set_watch(&mut self, watcher: &str, target: &str, address: &str, off: bool) -> Result<bool> {
        let sql = if off {
            "DELETE FROM watch WHERE watcher=?1 AND target=?2"
        } else {
            "INSERT OR IGNORE INTO watch VALUES (?1,?2)"
        };
        let changed = self.tx.execute(sql, params![watcher, target])? > 0;
        if changed {
            self.change(if off { "unwatch" } else { "watch" }, None, address)?;
        }
        Ok(changed)
    }

    fn dm_room(&mut self, sender: &str, target: &str) -> Result<(String, String)> {
        let peer = resolve(&self.tx, target)?;
        if sender == peer {
            return Err(denied("Choose a different session for the DM."));
        }
        let author = address_of(&self.tx, sender)
            .map_err(|_| denied("Join a shared team room before sending a DM."))?;
        let mut pair = [author.as_str(), target];
        pair.sort_unstable();
        let name = format!("dm:{}:{}", pair[0], pair[1]);
        if !member(&self.tx, sender, &name)? {
            if !shared_room(&self.tx, sender, &peer, true)? {
                return Err(denied("Join a shared team room before sending a DM."));
            }
            self.tx
                .execute("INSERT INTO room VALUES (?1,'dm')", [&name])?;
            let position = self.change("room", Some(&name), &name)?;
            for id in [sender, &peer] {
                self.tx.execute(
                    "INSERT INTO member VALUES (?1,?2,?3,NULL)",
                    params![name, id, position.rev],
                )?;
            }
        }
        Ok((name, peer))
    }

    fn post(&mut self, principal: &Principal, input: PostInput) -> Result<Value> {
        let sender = principal.as_str();
        let id = input.id.to_string();
        let intent = serde_json::to_string(&input)?;
        let existing = self
            .tx
            .query_row(
                "SELECT author,intent,result FROM post WHERE id=?1",
                [&id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((author, stored, result)) = existing {
            if author != sender || stored.as_deref() != Some(&intent) {
                return Err(Fault::new(
                    Kind::Conflict,
                    "This post id already names a different intent.",
                ));
            }
            let mut result: Value = serde_json::from_str(
                &result.ok_or_else(|| Fault::new(Kind::Runtime, "Stored post has no result."))?,
            )?;
            result["duplicate"] = json!(true);
            result["changed"] = json!(false);
            return Ok(result);
        }
        let mut recipients = BTreeSet::new();
        let room = if let Some(address) = input.target.strip_prefix('@') {
            let (name, peer) = self.dm_room(sender, address)?;
            recipients.insert(peer);
            name
        } else {
            require_member(&self.tx, sender, &input.target)?;
            input.target
        };
        for address in &input.mentions {
            let id = resolve(&self.tx, address)?;
            require_member(&self.tx, &id, &room)?;
            recipients.insert(id);
        }
        let reply = input.reply_to.map(|reply| reply.to_string());
        if let Some(reply) = &reply {
            let exists: bool = self.tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM post WHERE id=?1 AND room=?2)",
                params![reply, room],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(Fault::new(
                    Kind::NotFound,
                    "The reply target was not found in this room.",
                ));
            }
        }
        let mut targets = Vec::new();
        for recipient in &recipients {
            let address = address_of(&self.tx, recipient)?;
            if input.watch && recipient != sender {
                self.set_watch(sender, recipient, &address, false)?;
            }
            targets
                .push(json!({"address":address,"reachability":reachability(&self.tx,recipient)?}));
        }
        let position = self.change("post", Some(&room), &id)?;
        let seq = next_seq(&self.tx, &room)?;
        let result = json!({"id":id,"room":room,"seq":seq,"rev":position.rev,"ordinal":position.ordinal,"targets":targets,"duplicate":false,"changed":true});
        self.tx.execute(
            "INSERT INTO post VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                id,
                room,
                seq,
                position.rev,
                position.ordinal,
                sender,
                input.body,
                reply,
                intent,
                self.now,
                serde_json::to_string(&result)?
            ],
        )?;
        self.insert_mentions(&id, recipients.iter())?;
        Ok(result)
    }

    fn notice(&mut self, subject: &str, room: &str, address: &str, reason: &str) -> Result<()> {
        let recipients = strings(&self.tx, "
            SELECT candidate FROM (
                SELECT p.author AS candidate FROM post p JOIN mention m ON m.post=p.id
                LEFT JOIN cursor c ON c.session=m.session
                JOIN member b ON b.room=p.room AND b.session=m.session
                WHERE p.room=?1 AND m.session=?2 AND (p.rev,p.ordinal)>(coalesce(c.rev,0),coalesce(c.ordinal,0))
                  AND b.joined_rev<=p.rev AND (b.left_rev IS NULL OR b.left_rev=(SELECT rev FROM state))
                UNION SELECT watcher FROM watch WHERE target=?2
            ) JOIN member a ON a.session=candidate AND a.room=?1 AND a.left_rev IS NULL
            WHERE candidate<>?2 ORDER BY candidate", params![room,subject])?;
        let id = Uuid::new_v4().to_string();
        let position = self.change("post", Some(room), &id)?;
        let seq = next_seq(&self.tx, room)?;
        self.tx.execute(
            "INSERT INTO post VALUES (?1,?2,?3,?4,?5,'system',?6,NULL,NULL,?7,NULL)",
            params![
                id,
                room,
                seq,
                position.rev,
                position.ordinal,
                format!("@{address} {reason}."),
                self.now
            ],
        )?;
        self.insert_mentions(&id, recipients.iter())
    }

    fn insert_mentions<'a>(
        &self,
        id: &str,
        recipients: impl Iterator<Item = &'a String>,
    ) -> Result<()> {
        let mut insert = self
            .tx
            .prepare_cached("INSERT INTO mention VALUES (?1,?2)")?;
        for recipient in recipients {
            insert.execute(params![id, recipient])?;
        }
        Ok(())
    }

    fn detach(&mut self, id: &str) -> Result<()> {
        if self.tx.execute(
            "UPDATE attachment SET detached_at=?2 WHERE session=?1 AND detached_at IS NULL",
            params![id, self.now],
        )? == 1
        {
            self.change("detach", None, &address_of(&self.tx, id)?)?;
        }
        Ok(())
    }
}

fn next_seq(db: &Connection, room: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(seq),0)+1 FROM post WHERE room=?1",
        [room],
        |row| row.get(0),
    )?)
}

fn position_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Position> {
    Ok(Position {
        rev: row.get(0)?,
        ordinal: row.get(1)?,
    })
}

fn cursor(db: &Connection, id: &str) -> Result<Position> {
    Ok(db
        .query_row(
            "SELECT rev,ordinal FROM cursor WHERE session=?1",
            [id],
            position_row,
        )
        .optional()?
        .unwrap_or_default())
}

fn strings(db: &Connection, sql: &str, values: impl rusqlite::Params) -> Result<Vec<String>> {
    let mut query = db.prepare_cached(sql)?;
    Ok(query
        .query_map(values, |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn address_of(db: &Connection, id: &str) -> Result<String> {
    db.query_row("SELECT address FROM session WHERE id=?1", [id], |row| {
        row.get(0)
    })
    .optional()?
    .ok_or_else(|| Fault::new(Kind::NotFound, "The session has not joined a room."))
}

fn resolve(db: &Connection, address: &str) -> Result<String> {
    db.query_row(
        "SELECT id FROM session WHERE address=?1",
        [address],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| Fault::new(Kind::NotFound, "The address was not found."))
}

fn denied(message: &str) -> Fault {
    Fault::new(Kind::PermissionDenied, message)
}

fn member(db: &Connection, id: &str, room: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM member WHERE room=?1 AND session=?2 AND left_rev IS NULL)",
        params![room, id],
        |row| row.get(0),
    )?)
}

fn require_member(db: &Connection, id: &str, room: &str) -> Result<()> {
    if !member(db, id, room)? {
        return Err(denied("Room access requires current membership."));
    }
    Ok(())
}

fn shared_room(db: &Connection, a: &str, b: &str, teams_only: bool) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM member a JOIN member b ON b.room=a.room JOIN room r ON r.id=a.room WHERE a.session=?1 AND b.session=?2 AND a.left_rev IS NULL AND b.left_rev IS NULL AND (NOT ?3 OR r.kind='team'))",params![a,b,teams_only],|row| row.get(0))?)
}

fn reachability(db: &Connection, id: &str) -> Result<Reachability> {
    let time: Option<Option<Millis>> = db
        .query_row(
            "SELECT detached_at FROM attachment WHERE session=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match time {
        None => Reachability::Unknown,
        Some(None) => Reachability::Connected,
        Some(Some(since)) => Reachability::Disconnected { since },
    })
}
