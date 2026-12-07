use crate::{
    kernel::{self, Fault, Kind, Millis, Position, Principal, Result, WAKE_HINT},
    store::{SnapshotCursor, SnapshotKey, Store},
    wire::{self, Id, Peer, Role},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const NEXT_POLL_MS: u64 = 1000;
const DEFAULT_HEARTBEAT_MS: u64 = 30_000;
const MAX_BATCH: i64 = 64;
const MAX_SNAPSHOT_PAGE_TOKEN: usize = 512;
const SNAPSHOT_TAG_LEN: usize = 32;
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Topic {
    Wake(Principal),
    Fact,
}

impl Topic {
    pub fn parse(name: &str, arguments: Value, peer: &Peer) -> Result<Self> {
        match name {
            "wake" if peer.role != Role::Operator => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct WakeArgs {
                    session: String,
                }
                let principal = Principal::parse(&wire::params::<WakeArgs>(arguments)?.session)?;
                if peer.role == Role::Cli
                    && peer
                        .principal
                        .as_ref()
                        .is_some_and(|bound| bound != &principal)
                {
                    return Err(Fault::new(
                        Kind::PermissionDenied,
                        "A CLI stream must use its bound session.",
                    ));
                }
                Ok(Self::Wake(principal))
            }
            "fact" if peer.role == Role::Operator => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct FactArgs {}
                wire::params::<FactArgs>(arguments)?;
                Ok(Self::Fact)
            }
            "wake" | "fact" => Err(Fault::new(
                Kind::PermissionDenied,
                "This role is not permitted to follow that event type.",
            )),
            _ => Err(Fault::new(Kind::NotFound, "The event type was not found.")),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Wake(_) => "wake",
            Self::Fact => "fact",
        }
    }

    fn scope(&self) -> &str {
        match self {
            Self::Wake(principal) => principal.as_str(),
            Self::Fact => "operator",
        }
    }

    pub fn host(&self, peer: &Peer) -> Option<&Principal> {
        match self {
            Self::Wake(principal) if peer.role == Role::AgentMcp => Some(principal),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Subscribe {
    name: String,
    #[serde(default = "empty_object")]
    arguments: Value,
    cursor: Option<String>,
    max_age_ms: Option<u64>,
    max_events: Option<i64>,
    heartbeat_ms: Option<u64>,
}

fn empty_object() -> Value {
    json!({})
}

impl Subscribe {
    pub fn resolve(self, peer: &Peer, stream: bool) -> Result<Subscription> {
        if self.max_events.is_some_and(|value| value < 1)
            || self.cursor.as_ref().is_some_and(|value| value.len() > 1024)
            || stream && self.max_events.is_some()
            || !stream && self.heartbeat_ms.is_some()
        {
            return Err(Fault::usage(
                "Use a valid cursor and delivery-specific options from rpc.discover.",
            ));
        }
        Ok(Subscription {
            topic: Topic::parse(&self.name, self.arguments, peer)?,
            cursor: self.cursor,
            max_age_ms: self.max_age_ms,
            max_events: self.max_events.unwrap_or(MAX_BATCH).min(MAX_BATCH),
            heartbeat_ms: self
                .heartbeat_ms
                .unwrap_or(DEFAULT_HEARTBEAT_MS)
                .clamp(100, 120_000),
        })
    }
}

pub struct Subscription {
    pub topic: Topic,
    pub cursor: Option<String>,
    pub max_age_ms: Option<u64>,
    pub max_events: i64,
    pub heartbeat_ms: u64,
}

pub fn check_version(args: &Value, id: &Id) -> Option<Value> {
    let meta = args.get("_meta")?;
    if !meta.is_object() {
        return Some(wire::fault(
            id,
            &Fault::usage("MCP _meta must be an object."),
            true,
        ));
    }
    let version = meta.get(PROTOCOL_VERSION)?;
    let Some(version) = version.as_str() else {
        return Some(wire::fault(
            id,
            &Fault::usage("MCP protocol version must be a string."),
            true,
        ));
    };
    (version != wire::MCP_VERSION).then(|| json!({"jsonrpc":"2.0","id":id,"error":{
        "code":-32022,"message":"Unsupported protocol version","data":{"supported":[wire::MCP_VERSION],"requested":version}
    }}))
}

pub fn discovery() -> Value {
    json!({"resultType":"complete","supportedVersions":[wire::MCP_VERSION],
        "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"agent-post","version":env!("CARGO_PKG_VERSION")}},
        "capabilities":{"extensions":{wire::EVENTS:{}}}})
}

pub fn list(role: Role) -> Value {
    let (name, description, input, payload) = if role == Role::Operator {
        (
            "fact",
            "An ordered change reference for an operator snapshot.",
            json!({"type":"object","additionalProperties":false}),
            json!({"type":"object","properties":{"kind":{"type":"string"},"room":{"type":"string"},"ref":{"type":"string"}},"required":["kind","ref"],"additionalProperties":false}),
        )
    } else {
        (
            "wake",
            "A scoped session has a new attention item.",
            json!({"type":"object","properties":{"session":{"type":"string"}},"required":["session"],"additionalProperties":false}),
            json!({"type":"object","properties":{"hint":{"const":WAKE_HINT}},"required":["hint"],"additionalProperties":false}),
        )
    };
    json!({"resultType":"complete","events":[{"name":name,"description":description,"delivery":["push","poll"],"inputSchema":input,"payloadSchema":payload}]})
}

pub struct CursorCodec {
    key: Vec<u8>,
}

impl CursorCodec {
    pub fn new(store_id: &str, path_identity: &str) -> Self {
        let key = [store_id.as_bytes(), path_identity.as_bytes()].concat();
        Self { key }
    }

    fn mac(&self, domain: &str, topic: &Topic, position: &[u8]) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts any key length");
        for field in [
            domain.as_bytes(),
            topic.name().as_bytes(),
            topic.scope().as_bytes(),
        ] {
            mac.update(field);
            mac.update(&[0]);
        }
        mac.update(position);
        mac
    }

    fn encode(&self, domain: &str, topic: &Topic, position: Position) -> String {
        let prefix = [position.rev.to_be_bytes(), position.ordinal.to_be_bytes()].concat();
        let tag = self.mac(domain, topic, &prefix).finalize().into_bytes();
        URL_SAFE_NO_PAD.encode([prefix.as_slice(), tag.as_slice()].concat())
    }

    fn decode(&self, topic: &Topic, cursor: &str) -> Option<Position> {
        let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
        let (position, tag) = bytes.split_at_checked(16)?;
        self.mac("cursor", topic, position).verify_slice(tag).ok()?;
        Some(Position {
            rev: i64::from_be_bytes(position[..8].try_into().ok()?),
            ordinal: i64::from_be_bytes(position[8..].try_into().ok()?),
        })
    }

    pub fn resolve(&self, store: &Store, subscription: &Subscription) -> Result<(Position, bool)> {
        let head = store.head()?;
        let Some(raw) = &subscription.cursor else {
            return Ok((head, false));
        };
        let Some(position) = self.decode(&subscription.topic, raw) else {
            return Ok((head, true));
        };
        if position < store.floor()? || position > head {
            Ok((head, true))
        } else {
            Ok((position, false))
        }
    }

    pub fn issue_page(&self, owner: &Principal, lower: Position, upper: Position) -> String {
        let topic = Topic::Wake(owner.clone());
        let positions = [lower.rev, lower.ordinal, upper.rev, upper.ordinal];
        let bytes: Vec<_> = positions.into_iter().flat_map(i64::to_be_bytes).collect();
        let tag = self.mac("accept", &topic, &bytes).finalize().into_bytes();
        URL_SAFE_NO_PAD.encode([bytes.as_slice(), tag.as_slice()].concat())
    }

    pub fn page(&self, owner: &Principal, token: &str) -> Result<(Position, Position)> {
        let bad_token = || {
            Fault::new(
                Kind::PermissionDenied,
                "The attention token was not issued to this session and store.",
            )
        };
        if token.len() != 86 {
            return Err(bad_token());
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| bad_token())?;
        let (positions, tag) = bytes.split_at_checked(32).ok_or_else(bad_token)?;
        self.mac("accept", &Topic::Wake(owner.clone()), positions)
            .verify_slice(tag)
            .map_err(|_| bad_token())?;
        let field = |offset| {
            i64::from_be_bytes(
                positions[offset..offset + 8]
                    .try_into()
                    .expect("fixed-length position"),
            )
        };
        Ok((
            Position {
                rev: field(0),
                ordinal: field(8),
            },
            Position {
                rev: field(16),
                ordinal: field(24),
            },
        ))
    }

    pub fn snapshot_cursor(&self, at: Position) -> String {
        self.encode("cursor", &Topic::Fact, at)
    }

    pub fn issue_snapshot_page(&self, cursor: &SnapshotCursor) -> String {
        let mut payload = Vec::with_capacity(64);
        payload.extend_from_slice(&cursor.watermark.rev.to_be_bytes());
        payload.extend_from_slice(&cursor.watermark.ordinal.to_be_bytes());
        match &cursor.last {
            SnapshotKey::Session(address) => {
                payload.push(0);
                push_str(&mut payload, address);
            }
            SnapshotKey::Room(id) => {
                payload.push(1);
                push_str(&mut payload, id);
            }
            SnapshotKey::Member { room, address } => {
                payload.push(2);
                push_str(&mut payload, room);
                push_str(&mut payload, address);
            }
            SnapshotKey::Watch { watcher, target } => {
                payload.push(3);
                push_str(&mut payload, watcher);
                push_str(&mut payload, target);
            }
        }
        let tag = self
            .mac("snapshot-page", &Topic::Fact, &payload)
            .finalize()
            .into_bytes();
        URL_SAFE_NO_PAD.encode([payload.as_slice(), tag.as_slice()].concat())
    }

    pub fn snapshot_page(&self, token: &str) -> Result<SnapshotCursor> {
        let bad =
            || Fault::usage("The snapshot page cursor is invalid or was issued for another store.");
        if token.is_empty() || token.len() > MAX_SNAPSHOT_PAGE_TOKEN {
            return Err(bad());
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_| bad())?;
        let payload_len = bytes.len().checked_sub(SNAPSHOT_TAG_LEN).ok_or_else(bad)?;
        let (payload, tag) = bytes.split_at(payload_len);
        self.mac("snapshot-page", &Topic::Fact, payload)
            .verify_slice(tag)
            .map_err(|_| bad())?;
        let (header, mut rest) = payload.split_at_checked(17).ok_or_else(bad)?;
        let watermark = Position {
            rev: i64::from_be_bytes(header[0..8].try_into().expect("8-byte rev")),
            ordinal: i64::from_be_bytes(header[8..16].try_into().expect("8-byte ordinal")),
        };
        let last = match header[16] {
            0 => SnapshotKey::Session(take_str(&mut rest).ok_or_else(bad)?),
            1 => SnapshotKey::Room(take_str(&mut rest).ok_or_else(bad)?),
            2 => SnapshotKey::Member {
                room: take_str(&mut rest).ok_or_else(bad)?,
                address: take_str(&mut rest).ok_or_else(bad)?,
            },
            3 => SnapshotKey::Watch {
                watcher: take_str(&mut rest).ok_or_else(bad)?,
                target: take_str(&mut rest).ok_or_else(bad)?,
            },
            _ => return Err(bad()),
        };
        if !rest.is_empty() {
            return Err(bad());
        }
        Ok(SnapshotCursor { watermark, last })
    }

    pub fn active(&self, stream: &Stream, id: &Id, truncated: bool) -> Value {
        wire::notification(
            "notifications/events/active",
            json!({"cursor":self.encode("cursor",&stream.topic,stream.position),"truncated":truncated,
            "heartbeatMs":stream.heartbeat.as_millis(),"_meta":correlation(id)}),
        )
    }

    pub fn heartbeat(&self, stream: &Stream, id: &Id) -> Value {
        wire::notification(
            "notifications/events/heartbeat",
            json!({"cursor":self.encode("cursor",&stream.topic,stream.position),"_meta":correlation(id)}),
        )
    }

    pub fn poll(&self, store: &Store, request: &Subscription) -> Result<Value> {
        let (position, truncated) = self.resolve(store, request)?;
        let batch = self.batch(
            store,
            &request.topic,
            position,
            request.max_age_ms,
            request.max_events,
        )?;
        let reset = truncated || batch.truncated;
        Ok(
            json!({"resultType":"complete","events":if reset { Vec::new() } else { batch.events },"cursor":self.encode("cursor",&request.topic,batch.position),"truncated":reset,
            "hasMore":batch.more && !reset,"nextPollMs":NEXT_POLL_MS}),
        )
    }

    pub fn batch(
        &self,
        store: &Store,
        topic: &Topic,
        position: Position,
        max_age_ms: Option<u64>,
        limit: i64,
    ) -> Result<Batch> {
        let head = store.head()?;
        if position < store.floor()? {
            return Ok(Batch::reset(head));
        }
        let items: Vec<_> = match topic {
            Topic::Wake(principal) => store
                .wakes(principal, position, limit + 1)?
                .into_iter()
                .map(|(pos, at)| (pos, at, json!({"hint":WAKE_HINT})))
                .collect(),
            Topic::Fact => store
                .facts(position, limit + 1)?
                .into_iter()
                .map(|item| {
                    let mut data = json!({"kind":item.kind,"ref":item.reference});
                    if let Some(room) = item.room {
                        data["room"] = json!(room);
                    }
                    (item.position, item.at, data)
                })
                .collect(),
        };
        let cutoff = max_age_ms
            .map(|age| kernel::now().saturating_sub(i64::try_from(age).unwrap_or(i64::MAX)));
        if cutoff.is_some_and(|oldest| items.iter().any(|item| item.1 < oldest)) {
            return Ok(Batch::reset(head));
        }
        let more = items.len() > limit as usize;
        let mut last = position;
        let mut events = Vec::new();
        for (position, at, data) in items.into_iter().take(limit as usize) {
            let timestamp = timestamp(at)?;
            events.push(json!({"eventId":self.encode("event",topic,position),"name":topic.name(),"timestamp":timestamp,
                "data":data,"cursor":self.encode("cursor",topic,position)}));
            last = position;
        }
        Ok(Batch {
            events,
            position: if more { last } else { head },
            more,
            truncated: false,
        })
    }
}

fn push_str(buf: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    let len = u16::try_from(bytes.len()).expect("snapshot key fits in u16");
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn take_str(input: &mut &[u8]) -> Option<String> {
    let (len_bytes, rest) = input.split_at_checked(2)?;
    let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
    let (bytes, rest) = rest.split_at_checked(len)?;
    *input = rest;
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

fn timestamp(at: Millis) -> Result<String> {
    DateTime::<Utc>::from_timestamp_millis(at)
        .map(|value| value.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| Fault::new(Kind::Runtime, "An event has an invalid timestamp."))
}

pub fn correlation(id: &Id) -> Value {
    json!({wire::SUBSCRIPTION_ID:id})
}

pub struct Batch {
    pub events: Vec<Value>,
    pub position: Position,
    pub more: bool,
    pub truncated: bool,
}

impl Batch {
    fn reset(position: Position) -> Self {
        Self {
            events: Vec::new(),
            position,
            more: false,
            truncated: true,
        }
    }
}

#[derive(Clone)]
pub struct Fence(Arc<AtomicBool>);

impl Fence {
    pub fn fresh() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
    pub fn cancel(&self) {
        self.0.store(false, Ordering::Release);
    }
    pub fn live(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub struct Stream {
    pub topic: Topic,
    pub position: Position,
    pub max_age_ms: Option<u64>,
    pub heartbeat: Duration,
    pub last_sent: Instant,
    pub fence: Fence,
}

#[cfg(test)]
mod tests {
    use super::super::Outgoing;
    use super::{Fence, json};
    use std::collections::{HashSet, VecDeque};

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    struct State {
        active: Option<usize>,
        opened: usize,
        pending: [bool; 3],
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Open,
        Cancel,
        Queue,
        Dispatch(usize),
    }

    fn explore(allow_stale: bool) -> Result<usize, Vec<Step>> {
        let first = State {
            active: None,
            opened: 0,
            pending: [false; 3],
        };
        let mut seen = HashSet::from([first]);
        let mut queue = VecDeque::from([(first, Vec::new())]);
        let commands = [
            Step::Open,
            Step::Cancel,
            Step::Queue,
            Step::Dispatch(0),
            Step::Dispatch(1),
            Step::Dispatch(2),
        ];
        while let Some((state, trace)) = queue.pop_front() {
            for command in commands {
                let mut trace = trace.clone();
                trace.push(command);
                let mut next = state;
                match command {
                    Step::Open if next.active.is_none() && next.opened < 3 => {
                        next.active = Some(next.opened);
                        next.opened += 1;
                    }
                    Step::Cancel if next.active.is_some() => next.active = None,
                    Step::Queue if next.active.is_some() => {
                        next.pending[next.active.unwrap()] = true
                    }
                    Step::Dispatch(generation) if next.pending[generation] => {
                        let fence = Fence::fresh();
                        let callback = fence.clone();
                        if next.active != Some(generation) && !allow_stale {
                            fence.cancel();
                        }
                        if (Outgoing {
                            value: json!(generation),
                            fence: Some(callback),
                        })
                        .live_value()
                        .is_some()
                            && next.active != Some(generation)
                        {
                            return Err(trace);
                        }
                        next.pending[generation] = false;
                    }
                    _ => continue,
                }
                if seen.insert(next) {
                    queue.push_back((next, trace));
                }
            }
        }
        Ok(seen.len())
    }

    #[test]
    fn reusing_a_request_id_fences_callbacks_from_every_old_generation() {
        assert_eq!(explore(false).unwrap(), 29);
        let witness = explore(true).expect_err("a missing generation fence must be observable");
        eprintln!("stale-callback witness: {witness:?}");
        assert!(matches!(witness.last(), Some(Step::Dispatch(_))));
    }

    #[test]
    fn snapshot_page_cursor_roundtrips_and_rejects_tampered_foreign_or_cross_domain_tokens() {
        use super::{CursorCodec, Kind, Position, SnapshotCursor, SnapshotKey};

        let codec = CursorCodec::new("store-a", "/tmp/home-a");
        let other_store = CursorCodec::new("store-b", "/tmp/home-a");
        let other_path = CursorCodec::new("store-a", "/tmp/home-b");
        let watermark = Position {
            rev: 42,
            ordinal: 3,
        };
        let cases = [
            SnapshotKey::Session("pi-a12b".into()),
            SnapshotKey::Room("dm:pi-a12b:pi-c34d".into()),
            SnapshotKey::Member {
                room: "team-alpha".into(),
                address: "pi-a12b".into(),
            },
            SnapshotKey::Watch {
                watcher: "pi-a12b".into(),
                target: "pi-c34d".into(),
            },
        ];
        for last in cases {
            let cursor = SnapshotCursor { watermark, last };
            let token = codec.issue_snapshot_page(&cursor);
            assert_eq!(codec.snapshot_page(&token).unwrap(), cursor);
            assert_eq!(
                other_store.snapshot_page(&token).unwrap_err().kind,
                Kind::Usage
            );
            assert_eq!(
                other_path.snapshot_page(&token).unwrap_err().kind,
                Kind::Usage
            );

            let mut tampered = token.clone();
            tampered.replace_range(..1, if tampered.starts_with('A') { "B" } else { "A" });
            assert_eq!(
                codec.snapshot_page(&tampered).unwrap_err().kind,
                Kind::Usage
            );
        }

        let fact_cursor = codec.snapshot_cursor(watermark);
        assert_eq!(
            codec.snapshot_page(&fact_cursor).unwrap_err().kind,
            Kind::Usage
        );
        assert_eq!(codec.snapshot_page("").unwrap_err().kind, Kind::Usage);
        assert_eq!(
            codec.snapshot_page(&"A".repeat(513)).unwrap_err().kind,
            Kind::Usage
        );
        assert_eq!(codec.snapshot_page("!!!").unwrap_err().kind, Kind::Usage);
    }
}
